//! Versioned, optional source-layout hints. Cached data never replaces target metadata
//! or proves local integrity: every reused range is checked against the target MD5.
use crate::{
    files::{STATE, open_existing, safe_path, sync_parent},
    manifest::{Asset, Package, valid_hash, wire},
};
use anyhow::{Context, Result, ensure};
use prost::{Message, bytes::Bytes};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{BufWriter, Read, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

const HEADER: &[u8; 8] = b"ZZUM\x01\0\0\0";
/// The header is followed by the MD5 of the payload, then the payload itself.
const PAYLOAD: usize = 24;
const MAX_CACHE: u64 = 64 * 1024 * 1024;

#[derive(Clone, PartialEq, Message)]
struct PackageIdentity {
    #[prost(string, tag = "1")]
    category: String,
    #[prost(string, tag = "2")]
    matching_field: String,
    #[prost(string, tag = "3")]
    manifest_id: String,
    #[prost(string, tag = "4")]
    checksum: String,
}

/// Assets stay encoded so that only one at a time is expanded, as in [`wire::Manifest`].
#[derive(Clone, PartialEq, Message)]
struct Record {
    #[prost(string, tag = "1")]
    version: String,
    #[prost(bytes = "bytes", repeated, tag = "2")]
    assets: Vec<Bytes>,
    #[prost(message, repeated, tag = "3")]
    packages: Vec<PackageIdentity>,
}

/// The installed release's layout, limited to assets that a changed file may reuse.
/// One fetched from the official service is complete, and worth caching for a later run.
pub struct Layout {
    pub assets: Vec<Asset>,
    pub fetched: Option<Vec<Package>>,
}

impl Layout {
    /// Keep what `wanted` files may reuse. The rest can then no longer be cached.
    pub fn only(mut self, wanted: &HashSet<&str>) -> Self {
        self.assets
            .retain(|asset| wanted.contains(asset.name.as_str()));
        self.fetched = None;
        self
    }
}

fn cache_path(root: &Path, version: &str) -> Result<PathBuf> {
    safe_path(
        root,
        &PathBuf::from(STATE)
            .join("manifests")
            .join(format!("{:x}.bin", md5::compute(version))),
    )
}

/// Missing, stale, oversized, or corrupt caches are misses, not repair failures.
/// Every asset is validated, but only those that `wanted` accepts are kept.
pub fn load(
    root: &Path,
    version: &str,
    wanted: impl Fn(&str) -> bool,
) -> Result<Option<Vec<Asset>>> {
    let Some(file) = open_existing(&cache_path(root, version)?)? else {
        return Ok(None);
    };
    if file.metadata()?.len() > MAX_CACHE {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(file.metadata()?.len())? + 1);
    file.take(MAX_CACHE + 1).read_to_end(&mut bytes)?;
    if bytes.len() < PAYLOAD || bytes.len() as u64 > MAX_CACHE || &bytes[..8] != HEADER {
        return Ok(None);
    }
    let bytes = Bytes::from(bytes);
    let payload = bytes.slice(PAYLOAD..);
    if md5::compute(&payload).as_slice() != &bytes[8..PAYLOAD] {
        return Ok(None);
    }
    let Ok(record) = Record::decode(payload) else {
        return Ok(None);
    };
    if record.version != version || record.packages.is_empty() {
        return Ok(None);
    }
    if record.packages.iter().any(|package| {
        package.manifest_id.is_empty()
            || !package
                .manifest_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !valid_hash(&package.checksum)
    }) {
        return Ok(None);
    }
    let mut names = HashSet::with_capacity(record.assets.len());
    let mut assets = Vec::new();
    for asset in record.assets {
        let Ok(asset) = wire::Asset::decode(asset)
            .map_err(anyhow::Error::from)
            .and_then(Asset::try_from)
        else {
            return Ok(None);
        };
        if !names.insert(asset.name.clone()) {
            return Ok(None);
        }
        if wanted(&asset.name) {
            assets.push(asset);
        }
    }
    Ok(Some(assets))
}

/// Called only under the modifying command's lock, never by `check`.
fn save<'a>(
    root: &Path,
    version: &str,
    packages: &[Package],
    assets: impl Iterator<Item = &'a Asset>,
) -> Result<()> {
    let path = cache_path(root, version)?;
    fs::create_dir_all(path.parent().context("No manifest cache directory")?)?;
    let path = cache_path(root, version)?;
    let temporary = safe_path(root, &PathBuf::from(STATE).join("manifests/snapshot.tmp"))?;
    let mut file = BufWriter::new(
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temporary)?,
    );
    file.write_all(HEADER)?;
    file.write_all(&[0; PAYLOAD - HEADER.len()])?;
    let mut digest = md5::Context::new();
    let mut size = PAYLOAD;
    // Concatenated protobuf encodings of one message merge into a single message, so
    // assets can be written one by one instead of copying the whole layout in memory.
    let mut write = |record: &Record| -> Result<()> {
        let bytes = record.encode_to_vec();
        size += bytes.len();
        ensure!(
            size as u64 <= MAX_CACHE,
            "Installed manifest cache exceeds 64 MiB"
        );
        digest.consume(&bytes);
        file.write_all(&bytes)?;
        Ok(())
    };
    write(&Record {
        version: version.to_owned(),
        assets: Vec::new(),
        packages: packages
            .iter()
            .map(|package| PackageIdentity {
                category: package.category_id.clone(),
                matching_field: package.matching_field.clone(),
                manifest_id: package.manifest.id.clone(),
                checksum: package.manifest.checksum.clone(),
            })
            .collect(),
    })?;
    for asset in assets {
        write(&Record {
            assets: vec![wire::Asset::try_from(asset)?.encode_to_vec().into()],
            ..Record::default()
        })?;
    }
    let file = file
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)?;
    file.write_all_at(digest.finalize().as_slice(), HEADER.len() as u64)?;
    file.sync_all()?;
    fs::rename(&temporary, &path)?;
    sync_parent(&path)
}

pub fn remember<'a>(
    root: &Path,
    version: &str,
    packages: &[Package],
    assets: impl Iterator<Item = &'a Asset>,
) {
    if let Err(error) = save(root, version, packages, assets) {
        notice!("warning: could not cache installed chunk layout: {error:#}");
    }
}
