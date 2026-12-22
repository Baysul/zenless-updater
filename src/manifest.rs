use crate::hashing::{Md5, hex, parse};
use anyhow::{Context, Result, bail, ensure};
use prost::{Message, bytes::Bytes};
use serde::Deserialize;
use std::{
    collections::HashSet,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const MAX_CHUNK: i64 = 64 * 1024 * 1024;

/// Official protobuf messages, decoded only long enough to validate into [`Asset`].
pub mod wire {
    use prost::{Message, bytes::Bytes};

    /// Assets stay encoded, as slices of the manifest, so that only one at a time is
    /// expanded. Protobuf encodes nested messages and byte strings identically.
    #[derive(Clone, PartialEq, Message)]
    pub struct Manifest {
        #[prost(bytes = "bytes", repeated, tag = "1")]
        pub assets: Vec<Bytes>,
    }

    #[derive(Clone, PartialEq, Message)]
    pub struct Asset {
        #[prost(string, tag = "1")]
        pub name: String,
        #[prost(message, repeated, tag = "2")]
        pub chunks: Vec<Chunk>,
        #[prost(int32, tag = "3")]
        pub kind: i32,
        #[prost(int64, tag = "4")]
        pub size: i64,
        #[prost(string, tag = "5")]
        pub hash: String,
    }

    /// Tag 7 holds an MD5 of the compressed bytes. It is not read: the exact compressed
    /// size, decoded size and decoded MD5 already decide whether a chunk is accepted.
    #[derive(Clone, PartialEq, Message)]
    pub struct Chunk {
        #[prost(string, tag = "1")]
        pub name: String,
        #[prost(string, tag = "2")]
        pub hash: String,
        #[prost(int64, tag = "3")]
        pub offset: i64,
        #[prost(int64, tag = "4")]
        pub size: i64,
        #[prost(int64, tag = "5")]
        pub decoded_size: i64,
    }
}

/// A validated file: its chunks cover it completely, in order and without overlap.
#[derive(Clone, Debug, PartialEq)]
pub struct Asset {
    pub name: String,
    pub hash: Md5,
    pub size: u64,
    pub chunks: Box<[Chunk]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    pub name: Box<str>,
    pub hash: Md5,
    pub offset: u64,
    pub size: u32,
    pub decoded_size: u32,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Download {
    pub url_prefix: String,
    #[serde(default)]
    pub url_suffix: String,
    pub compression: u8,
    pub encryption: u8,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ManifestInfo {
    pub id: String,
    pub checksum: String,
    pub compressed_size: String,
    pub uncompressed_size: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Package {
    pub category_id: String,
    pub matching_field: String,
    pub manifest: ManifestInfo,
    pub manifest_download: Download,
    pub chunk_download: Download,
}

#[derive(Clone, Deserialize)]
pub struct Category {
    #[serde(rename = "category_id")]
    pub id: String,
    pub matching_field: String,
    pub scenarios: Vec<String>,
}

#[derive(Deserialize)]
pub struct Branch {
    pub package_id: String,
    #[serde(rename = "branch")]
    pub name: String,
    pub password: String,
    pub tag: String,
    pub categories: Vec<Category>,
}

pub struct Entry {
    pub asset: Asset,
    pub download: Arc<Download>,
}

pub fn valid_hash(value: &str) -> bool {
    parse(value).is_some()
}

pub fn relative_path(name: &str) -> Result<PathBuf> {
    ensure!(
        !name.contains(['\\', ':', '\0']),
        "Unsafe manifest path: {name:?}"
    );
    let path = Path::new(name);
    ensure!(
        !name.is_empty() && !path.is_absolute(),
        "Unsafe manifest path: {name:?}"
    );
    ensure!(
        path.components().all(|c| matches!(c, Component::Normal(_))),
        "Unsafe manifest path: {name:?}"
    );
    ensure!(
        !name
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == ".."),
        "Unsafe manifest path: {name:?}"
    );
    ensure!(
        !name
            .split('/')
            .next()
            .unwrap_or_default()
            .eq_ignore_ascii_case(".zenless-updater"),
        "Reserved manifest path: {name}"
    );
    Ok(path.to_owned())
}

impl TryFrom<wire::Asset> for Asset {
    type Error = anyhow::Error;

    fn try_from(mut asset: wire::Asset) -> Result<Self> {
        relative_path(&asset.name)?;
        ensure!(
            asset.kind == 0,
            "Unsupported asset type {}: {}",
            asset.kind,
            asset.name
        );
        let (Ok(size), Some(hash)) = (u64::try_from(asset.size), parse(&asset.hash)) else {
            bail!("Invalid file metadata: {}", asset.name);
        };
        asset.chunks.sort_by_key(|c| c.offset);
        let mut end = 0i64;
        let mut chunks = Vec::with_capacity(asset.chunks.len());
        for chunk in asset.chunks {
            ensure!(
                !chunk.name.is_empty()
                    && chunk
                        .name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "Invalid chunk name"
            );
            let hash = parse(&chunk.hash).context("Invalid chunk checksum")?;
            ensure!(
                chunk.offset == end && chunk.size > 0 && chunk.decoded_size > 0,
                "Invalid chunk layout: {}",
                asset.name
            );
            ensure!(
                chunk.size <= MAX_CHUNK && chunk.decoded_size <= MAX_CHUNK,
                "Chunk exceeds 64 MiB safety limit"
            );
            end = end
                .checked_add(chunk.decoded_size)
                .context("Chunk offset overflow")?;
            chunks.push(Chunk {
                name: chunk.name.into_boxed_str(),
                hash,
                offset: u64::try_from(chunk.offset)?,
                size: u32::try_from(chunk.size)?,
                decoded_size: u32::try_from(chunk.decoded_size)?,
            });
        }
        ensure!(end == asset.size, "Incomplete chunk layout: {}", asset.name);
        Ok(Self {
            name: asset.name,
            hash,
            size,
            chunks: chunks.into_boxed_slice(),
        })
    }
}

impl TryFrom<&Asset> for wire::Asset {
    type Error = anyhow::Error;

    fn try_from(asset: &Asset) -> Result<Self> {
        Ok(Self {
            name: asset.name.clone(),
            chunks: asset
                .chunks
                .iter()
                .map(|chunk| {
                    Ok(wire::Chunk {
                        name: chunk.name.to_string(),
                        hash: hex(&chunk.hash),
                        offset: i64::try_from(chunk.offset)?,
                        size: i64::from(chunk.size),
                        decoded_size: i64::from(chunk.decoded_size),
                    })
                })
                .collect::<Result<_>>()?,
            kind: 0,
            size: i64::try_from(asset.size)?,
            hash: hex(&asset.hash),
        })
    }
}

/// Decode one official manifest into entries that share its download location.
pub fn decode_entries(bytes: Vec<u8>, download: &Download) -> Result<Vec<Entry>> {
    let download = Arc::new(download.clone());
    let manifest = wire::Manifest::decode(Bytes::from(bytes)).context("Invalid Sophon protobuf")?;
    let mut entries = Vec::with_capacity(manifest.assets.len());
    for asset in manifest.assets {
        let asset = wire::Asset::decode(asset).context("Invalid Sophon protobuf")?;
        if !["config.ini", "pkg_version"].contains(&asset.name.as_str()) {
            entries.push(Entry {
                asset: asset.try_into()?,
                download: Arc::clone(&download),
            });
        }
    }
    Ok(entries)
}

/// Sort by name, drop identical duplicates and reject conflicting ones.
pub fn validate_entries(entries: &mut Vec<Entry>) -> Result<()> {
    entries.sort_by(|a, b| a.asset.name.cmp(&b.asset.name));
    let mut seen = HashSet::with_capacity(entries.len());
    let mut unique: Vec<Entry> = Vec::with_capacity(entries.len());
    for entry in entries.drain(..) {
        let name = entry.asset.name.to_ascii_lowercase();
        if !seen.insert(name) {
            let previous = unique.last().context("Duplicate manifest entry")?;
            if previous.asset != entry.asset {
                bail!("Conflicting manifest path: {}", entry.asset.name);
            }
            continue;
        }
        unique.push(entry);
    }
    *entries = unique;
    ensure!(
        entries
            .iter()
            .any(|e| e.asset.name == "ZenlessZoneZero.exe"),
        "Manifest has no ZenlessZoneZero.exe"
    );
    ensure!(
        entries.iter().any(|e| e.asset.name == "version_info"),
        "Manifest has no version_info"
    );
    Ok(())
}
