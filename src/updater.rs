use crate::{
    api::Api,
    cancelled,
    files::{
        CHUNK_BUFFER, FileIdentity, STATE, atomic_write, game_path, identity, matches_chunk,
        matches_file, metadata, open_existing, open_stage, safe_path, stage_path, sync_parent,
        try_reflink,
    },
    manifest::{Asset, Category, Chunk, Entry, Package, validate_entries},
    transfer::{self, Resources},
};
use anyhow::{Context, Result, ensure};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

/// Language code, audio folder, and the name used by the official launcher.
const VOICES: [(&str, &str, &str); 4] = [
    ("zh-cn", "Cn", "Chinese"),
    ("en-us", "En", "English(US)"),
    ("ja-jp", "Jp", "Japanese"),
    ("ko-kr", "Kr", "Korean"),
];
/// Installed voice languages, one per line. The official launcher reads the first file
/// (`audio_pkg_scan_dir` in its game configuration) and the game keeps both.
const VOICE_LIST: &str = "ZenlessZoneZero_Data/Persistent/audio_lang_launcher";
const GAME_VOICE_LIST: &str = "ZenlessZoneZero_Data/Persistent/audio_lang";

/// The language a category belongs to, with the resource group it voices, if any:
/// `ja-jp` is the main Japanese pack and `ja-jp-10103` voices group `10103`.
fn voice_category(field: &str) -> Option<(&'static str, Option<&str>)> {
    VOICES.iter().find_map(|(language, _, _)| {
        let rest = field.strip_prefix(language)?;
        if rest.is_empty() {
            Some((*language, None))
        } else {
            Some((*language, Some(rest.strip_prefix('-')?)))
        }
    })
}

#[derive(Deserialize)]
struct LocalCategory {
    #[serde(rename = "fileName")]
    name: String,
    category: String,
}

pub fn select_packages(
    root: &Path,
    packages: Vec<Package>,
    categories: &[Category],
    full: bool,
    voices: &[String],
) -> Result<Vec<Package>> {
    let mut selected = HashSet::new();
    for category in categories {
        if category
            .scenarios
            .iter()
            .any(|s| s == "CATEGORY_SCENARIO_BASE")
        {
            selected.insert(category.matching_field.clone());
        }
    }
    selected.insert("game".to_owned());
    let local = game_path(root, "file_category_launcher")?;
    if let Some(file) = open_existing(&local)? {
        for line in BufReader::new(file).lines() {
            let record: LocalCategory =
                serde_json::from_str(&line?).context("Invalid local file_category_launcher")?;
            if metadata(&game_path(root, &record.name)?)?.is_some() {
                selected.insert(record.category);
            }
        }
    }
    let mut wanted_voices: HashSet<String> = voices.iter().cloned().collect();
    if voices.is_empty() {
        wanted_voices.extend(installed_voices(root)?);
    }
    // A newly added language has no files yet, so voice the groups that are installed.
    let voiced_groups: HashSet<String> = if voices.is_empty() {
        HashSet::new()
    } else {
        selected
            .iter()
            .map(|field| match voice_category(field) {
                Some((_, Some(group))) => group.to_owned(),
                _ => field.clone(),
            })
            .collect()
    };
    let available: HashSet<_> = packages.iter().map(|p| p.matching_field.as_str()).collect();
    for voice in &wanted_voices {
        ensure!(
            available.contains(voice.as_str()),
            "No official voice manifest for {voice}"
        );
    }
    for category in categories {
        ensure!(
            packages.iter().any(|p| p.category_id == category.id),
            "Missing official category {}",
            category.id
        );
    }
    Ok(packages
        .into_iter()
        .filter(|p| {
            let field = &p.matching_field;
            match voice_category(field) {
                Some((language, None)) => wanted_voices.contains(language),
                // The official service marks some of every language's groups as base.
                Some((language, Some(group))) => {
                    wanted_voices.contains(language)
                        && (full || selected.contains(field) || voiced_groups.contains(group))
                }
                None => full || selected.contains(field),
            }
        })
        .collect())
}

fn read_voice_list(root: &Path, name: &str) -> Result<Vec<String>> {
    Ok(crate::read_text(&game_path(root, name)?)?
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect())
}

/// Languages the official record lists, or whose main pack has files on disk.
pub fn installed_voices(root: &Path) -> Result<Vec<String>> {
    let listed = read_voice_list(root, VOICE_LIST)?;
    let mut installed = Vec::new();
    for (language, code, name) in VOICES {
        if listed.iter().any(|line| line.eq_ignore_ascii_case(name))
            || audio_files_present(root, code)?
        {
            installed.push(language.to_owned());
        }
    }
    Ok(installed)
}

/// Tell the game and the official launcher about installed languages. Only adds entries.
pub fn record_voices(root: &Path, voices: &[String]) -> Result<()> {
    for (list, short) in [(VOICE_LIST, false), (GAME_VOICE_LIST, true)] {
        let mut lines = read_voice_list(root, list)?;
        let before = lines.len();
        for (language, code, name) in VOICES {
            let entry = if short { code } else { name };
            if voices.iter().any(|voice| voice == language)
                && !lines.iter().any(|line| line.eq_ignore_ascii_case(entry))
            {
                lines.push(entry.to_owned());
            }
        }
        if lines.len() > before {
            let path = game_path(root, list)?;
            fs::create_dir_all(path.parent().context("No voice list directory")?)?;
            atomic_write(root, list, (lines.join("\r\n") + "\r\n").as_bytes())?;
        }
    }
    Ok(())
}

/// Numbered files such as `10100.pck` voice one resource group. Older runs installed some
/// for every language, so only the main pack's files show that a language is installed.
fn is_main_voice_file(name: &str) -> bool {
    !name
        .strip_suffix(".pck")
        .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
}

fn audio_files_present(root: &Path, code: &str) -> Result<bool> {
    for location in ["StreamingAssets", "Persistent"] {
        let relative = format!("ZenlessZoneZero_Data/{location}/Audio/Windows/Full/{code}");
        let path = game_path(root, &relative)?;
        if path.is_dir() {
            for item in fs::read_dir(path)? {
                let item = item?;
                ensure!(
                    !item.file_type()?.is_symlink(),
                    "Refusing voice-pack symlink"
                );
                if is_main_voice_file(&item.file_name().to_string_lossy())
                    && item.file_type()?.is_file()
                    && item.metadata()?.len() > 60
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

#[derive(Clone, Debug, Serialize)]
pub struct Group {
    pub name: String,
    pub files: usize,
    pub bytes: u64,
}

pub struct Selection {
    pub packages: Vec<Package>,
    pub entries: Vec<Entry>,
    pub restored: Vec<Group>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Evidence {
    Present,
    Recorded,
    Absent,
}

#[derive(Deserialize)]
struct RecordedFile {
    #[serde(rename = "remoteName")]
    name: String,
}

/// Files the official launcher, or a previous run, recorded as installed.
pub fn recorded_files(root: &Path) -> Result<Option<HashSet<String>>> {
    let Some(file) = open_existing(&game_path(root, "pkg_version")?)? else {
        return Ok(None);
    };
    let mut names = HashSet::new();
    let mut malformed = 0;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<RecordedFile>(&line) {
            Ok(record) => {
                names.insert(record.name);
            }
            Err(_) => malformed += 1,
        }
    }
    if names.is_empty() && malformed > 0 {
        return Ok(None);
    }
    Ok(Some(names))
}

/// Repair also trusts leftover version records, so a wholly deleted language comes back.
fn repairable_voices(root: &Path, recorded: Option<&HashSet<String>>) -> Result<HashSet<String>> {
    let mut records = Vec::new();
    for item in fs::read_dir(root)? {
        let name = item?.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("audio_") && name.ends_with("_pkg_version") {
            records.push(name);
        }
    }
    let mut wanted: HashSet<String> = installed_voices(root)?.into_iter().collect();
    for (language, code, name) in VOICES {
        let word = name.to_ascii_lowercase();
        if records.iter().any(|record| record.contains(&word))
            || recorded.is_some_and(|names| {
                let marker = format!("Audio/Windows/Full/{code}/");
                names.iter().any(|name| {
                    name.split_once(&marker)
                        .is_some_and(|(_, file)| is_main_voice_file(file))
                })
            })
        {
            wanted.insert(language.to_owned());
        }
    }
    Ok(wanted)
}

fn group_evidence(
    root: &Path,
    entries: &[Entry],
    recorded: Option<&HashSet<String>>,
) -> Result<Evidence> {
    for entry in entries {
        if metadata(&game_path(root, &entry.asset.name)?)?.is_some() {
            return Ok(Evidence::Present);
        }
    }
    if recorded.is_some_and(|names| {
        entries
            .iter()
            .any(|entry| names.contains(&entry.asset.name))
    }) {
        return Ok(Evidence::Recorded);
    }
    Ok(Evidence::Absent)
}

/// Repair keeps base categories, then adds any optional group or voice pack that local
/// records or leftover files mark as installed, so wholly deleted groups come back.
pub fn select_repair(
    root: &Path,
    packages: Vec<(Package, Vec<Entry>)>,
    categories: &[Category],
    full: bool,
    voices: &[String],
    recorded: Option<&HashSet<String>>,
) -> Result<Selection> {
    let base: HashSet<&str> = categories
        .iter()
        .filter(|category| {
            category
                .scenarios
                .iter()
                .any(|scenario| scenario == "CATEGORY_SCENARIO_BASE")
        })
        .map(|category| category.matching_field.as_str())
        .collect();
    for category in categories {
        ensure!(
            packages
                .iter()
                .any(|(package, _)| package.category_id == category.id),
            "Missing official category {}",
            category.id
        );
    }
    let wanted = if voices.is_empty() {
        repairable_voices(root, recorded)?
    } else {
        voices.iter().cloned().collect()
    };
    // Only official categories are installable groups; build manifests also carry
    // duplicate variants (for example "mini-en-us") that no category owns.
    let mut allowed: HashSet<&str> = categories
        .iter()
        .map(|category| category.matching_field.as_str())
        .collect();
    allowed.insert("game");
    for voice in &wanted {
        ensure!(
            allowed.contains(voice.as_str()),
            "No official voice manifest for {voice}"
        );
    }
    let mut selected = Vec::new();
    let mut restored = Vec::new();
    for (package, entries) in packages {
        let field = package.matching_field.clone();
        if !allowed.contains(field.as_str()) {
            continue;
        }
        let evidence = if field == "game" {
            Evidence::Present
        } else {
            group_evidence(root, &entries, recorded)?
        };
        let installable = full
            || field == "game"
            || base.contains(field.as_str())
            || evidence != Evidence::Absent;
        let required = match voice_category(&field) {
            Some((language, None)) => wanted.contains(language),
            Some((language, Some(_))) => wanted.contains(language) && installable,
            None => installable,
        };
        if !required {
            continue;
        }
        if field != "game" && evidence != Evidence::Present {
            restored.push(Group {
                name: field,
                files: entries.len(),
                bytes: entries
                    .iter()
                    .map(|entry| u64::try_from(entry.asset.size).unwrap_or(0))
                    .sum(),
            });
        }
        selected.push((package, entries));
    }
    let mut entries: Vec<Entry> = selected
        .iter()
        .flat_map(|(_, entries)| entries.iter().cloned())
        .collect();
    validate_entries(&mut entries)?;
    Ok(Selection {
        packages: selected.into_iter().map(|(package, _)| package).collect(),
        entries,
        restored,
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct Change {
    pub path: String,
    pub missing: bool,
    pub size: u64,
    pub download_bytes: u64,
}

#[derive(Clone, Copy)]
pub enum ChunkSource {
    Stage,
    Original(i64),
    Network,
}

pub struct ChunkPlan {
    pub source: ChunkSource,
    pub old_offset: Option<i64>,
}

pub struct FilePlan {
    pub entry: usize,
    pub chunks: Vec<ChunkPlan>,
    pub source_identity: Option<FileIdentity>,
    pub stage_identity: Option<FileIdentity>,
}

pub struct Plan {
    pub entries: Vec<Entry>,
    pub changed: Vec<FilePlan>,
    pub changes: Vec<Change>,
    pub download_bytes: u64,
    pub stage_bytes: u64,
    pub total_bytes: u64,
}

pub fn progress(total: u64, message: &str, quiet: bool) -> ProgressBar {
    let bar = if quiet {
        ProgressBar::hidden()
    } else {
        ProgressBar::new(total)
    };
    bar.set_style(
        ProgressStyle::with_template("{msg} [{wide_bar:.cyan/blue}] {pos}/{len} {elapsed_precise}")
            .expect("static progress template"),
    );
    bar.set_message(message.to_owned());
    bar
}

fn locate_chunk(
    stage: Option<&File>,
    source: Option<&File>,
    chunk: &Chunk,
    old_offset: Option<i64>,
    buffer: &mut [u8],
) -> Result<ChunkSource> {
    if matches_chunk(stage, chunk.offset, chunk.decoded_size, &chunk.hash, buffer)? {
        Ok(ChunkSource::Stage)
    } else if let Some(offset) = old_offset
        && offset != chunk.offset
        && matches_chunk(source, offset, chunk.decoded_size, &chunk.hash, buffer)?
    {
        Ok(ChunkSource::Original(offset))
    } else if matches_chunk(
        source,
        chunk.offset,
        chunk.decoded_size,
        &chunk.hash,
        buffer,
    )? {
        Ok(ChunkSource::Original(chunk.offset))
    } else {
        Ok(ChunkSource::Network)
    }
}

fn installed_size(entries: &[Entry]) -> Result<u64> {
    entries.iter().try_fold(0u64, |total, entry| {
        total
            .checked_add(u64::try_from(entry.asset.size).context("Negative file size")?)
            .context("Selected installation size overflow")
    })
}

pub fn scan(
    root: &Path,
    entries: Vec<Entry>,
    installed: Option<&[Asset]>,
    quiet: bool,
) -> Result<Plan> {
    let old_assets: HashMap<_, _> = installed
        .unwrap_or_default()
        .iter()
        .map(|asset| (asset.name.as_str(), asset))
        .collect();
    let total_bytes = installed_size(&entries)?;
    let bar = progress(entries.len() as u64, "Checking files", quiet);
    let control = crate::context::RunContext::current().cancel;
    let scan = || -> Result<Vec<Option<(FilePlan, Change)>>> {
        entries
            .par_iter()
            .enumerate()
            .map_init(
                || vec![0u8; CHUNK_BUFFER],
                |buffer, (index, entry)| {
                    cancelled()?;
                    let asset = &entry.asset;
                    let path = game_path(root, &asset.name)?;
                    let change = if matches_file(&path, asset.size, &asset.hash)? {
                        None
                    } else {
                        let existing = open_existing(&path)?;
                        let stage = open_existing(&stage_path(root, &asset.name, &asset.hash)?)?;
                        let source_identity = identity(existing.as_ref())?;
                        let stage_identity = identity(stage.as_ref())?;
                        let mut old_chunks = HashMap::new();
                        if let Some(old) = old_assets.get(asset.name.as_str()) {
                            for chunk in &old.chunks {
                                old_chunks
                                    .entry((chunk.hash.to_ascii_lowercase(), chunk.decoded_size))
                                    .or_insert(chunk.offset);
                            }
                        }
                        let mut chunks = Vec::with_capacity(asset.chunks.len());
                        let mut download_bytes = 0u64;
                        for chunk in &asset.chunks {
                            let old_offset = old_chunks
                                .get(&(chunk.hash.to_ascii_lowercase(), chunk.decoded_size))
                                .copied();
                            let source = locate_chunk(
                                stage.as_ref(),
                                existing.as_ref(),
                                chunk,
                                old_offset,
                                buffer,
                            )?;
                            if matches!(source, ChunkSource::Network) {
                                download_bytes +=
                                    u64::try_from(chunk.size).context("Negative chunk size")?;
                            }
                            chunks.push(ChunkPlan { source, old_offset });
                        }
                        Some((
                            FilePlan {
                                entry: index,
                                chunks,
                                source_identity,
                                stage_identity,
                            },
                            Change {
                                path: asset.name.clone(),
                                missing: existing.is_none(),
                                size: u64::try_from(asset.size).context("Negative file size")?,
                                download_bytes,
                            },
                        ))
                    };
                    bar.inc(1);
                    control.scanned(u64::try_from(asset.size)?);
                    Ok(change)
                },
            )
            .collect()
    };
    let result = control.scanning(total_bytes, scan);
    bar.finish_and_clear();
    let mut changes = Vec::new();
    let mut files = Vec::new();
    for (file, change) in result?.into_iter().flatten() {
        files.push(file);
        changes.push(change);
    }
    Ok(Plan {
        download_bytes: changes.iter().map(|c| c.download_bytes).sum(),
        stage_bytes: changes.iter().map(|c| c.size).sum(),
        total_bytes,
        entries,
        changed: files,
        changes,
    })
}

// Hold the persistent, original updater lock across planning when it exists.
// On first use, defer even creating the state directory until confirmation.
pub(crate) fn existing_lock(root: &Path) -> Result<Option<File>> {
    let path = safe_path(root, &PathBuf::from(STATE).join("lock"))?;
    if metadata(&path)?.is_none() {
        return Ok(None);
    }
    // Some filesystems require write access for an exclusive lock.
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    file.try_lock()
        .context("Another updater holds the game-directory lock")?;
    Ok(Some(file))
}

pub(crate) fn lock_for_apply(root: &Path, existing: Option<File>) -> Result<File> {
    let file = if let Some(file) = existing {
        file
    } else {
        fs::create_dir_all(safe_path(root, Path::new(STATE))?)?;
        let path = safe_path(root, &PathBuf::from(STATE).join("lock"))?;
        // If any cooperating updater ran since our scan, its lock file now
        // exists. Never apply the older plan; a fresh run will take that lock.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .context("Could not reserve new updater lock; rerun to check the current plan")?;
        file.try_lock()
            .context("Another updater holds the game-directory lock")?;
        file
    };
    fs::create_dir_all(safe_path(root, &PathBuf::from(STATE).join("staging"))?)?;
    Ok(file)
}

enum StageContents {
    Empty,
    Cloned,
    Resumed { unchanged: bool },
}

struct StagedFile<'a> {
    entry: &'a Entry,
    plan: &'a FilePlan,
    path: PathBuf,
    source: Option<File>,
    stage: File,
    contents: StageContents,
    source_unchanged: bool,
}

fn should_reflink(entry: &Entry, plan: &FilePlan, source_size: u64) -> Result<bool> {
    let reusable =
        entry
            .asset
            .chunks
            .iter()
            .zip(&plan.chunks)
            .try_fold(0u64, |bytes, (chunk, planned)| {
                if matches!(planned.source, ChunkSource::Original(offset) if offset == chunk.offset)
                {
                    bytes
                        .checked_add(u64::try_from(chunk.decoded_size)?)
                        .context("Reusable chunk size overflow")
                } else {
                    Ok(bytes)
                }
            })?;
    let clone_size = source_size.max(u64::try_from(entry.asset.size)?);
    // A conservative starting policy, not a measured optimum: amortize clone
    // setup, and avoid seeding mostly overwritten or immediately discarded data.
    Ok(reusable >= 1024 * 1024 && reusable >= clone_size.div_ceil(2))
}

fn prepare_stage<'a>(root: &Path, entry: &'a Entry, plan: &'a FilePlan) -> Result<StagedFile<'a>> {
    let asset = &entry.asset;
    ensure!(
        asset.chunks.len() == plan.chunks.len(),
        "Chunk plan length mismatch"
    );
    let source = open_existing(&game_path(root, &asset.name)?)?;
    let source_unchanged = identity(source.as_ref())? == plan.source_identity;
    let path = stage_path(root, &asset.name, &asset.hash)?;
    let (stage, fresh) = open_stage(&path)?;
    let contents = if !fresh {
        StageContents::Resumed {
            unchanged: Some(FileIdentity::of(&stage)?) == plan.stage_identity,
        }
    } else if let Some(source) = &source
        && source_unchanged
        && should_reflink(entry, plan, source.metadata()?.len())?
        && try_reflink(source, &stage)
            .with_context(|| format!("Preparing reflink stage for {}", asset.name))?
    {
        StageContents::Cloned
    } else {
        StageContents::Empty
    };
    // Clone the empty stage before sizing it: an unaligned source EOF can make
    // FICLONE fail if the destination was already extended beyond that EOF.
    let size = u64::try_from(asset.size).context("Negative file size")?;
    if stage.metadata()?.len() != size {
        stage.set_len(size)?;
    }
    Ok(StagedFile {
        entry,
        plan,
        path,
        source,
        stage,
        contents,
        source_unchanged,
    })
}

// Returns true only when a verified chunk actually came from the network.
fn stage_chunk(
    api: &Api,
    file: &StagedFile<'_>,
    index: usize,
    resources: &Resources,
    buffer: &mut [u8],
) -> Result<bool> {
    crate::context::RunContext::current().cancel.checkpoint()?;
    let chunk = &file.entry.asset.chunks[index];
    let planned = &file.plan.chunks[index];
    let check_stage = match file.contents {
        StageContents::Empty => false,
        // A clone is unverified: hash every target range before leaving it alone.
        StageContents::Cloned => true,
        StageContents::Resumed { unchanged } => {
            !unchanged || matches!(planned.source, ChunkSource::Stage)
        }
    };
    if check_stage {
        let _disk = resources.disk()?;
        if matches_chunk(
            Some(&file.stage),
            chunk.offset,
            chunk.decoded_size,
            &chunk.hash,
            buffer,
        )? {
            return Ok(false);
        }
    }
    if let Some(source) = &file.source
        && !(matches!(planned.source, ChunkSource::Network) && file.source_unchanged)
    {
        let offset = match planned.source {
            ChunkSource::Original(offset) => offset,
            _ => planned.old_offset.unwrap_or(chunk.offset),
        };
        if transfer::copy_local(source, &file.stage, chunk, offset, resources, buffer)?
            || (offset != chunk.offset
                && transfer::copy_local(
                    source,
                    &file.stage,
                    chunk,
                    chunk.offset,
                    resources,
                    buffer,
                )?)
        {
            return Ok(false);
        }
    }
    api.stream_chunk(&file.entry.download, chunk, &file.stage, resources, buffer)?;
    Ok(true)
}

fn finish_stage(file: &StagedFile<'_>, resources: &Resources) -> Result<FileIdentity> {
    cancelled()?;
    let _disk = resources.disk()?;
    let current = open_existing(&file.path)?.context("Staging file disappeared")?;
    ensure!(
        FileIdentity::of(&file.stage)?.same_file(FileIdentity::of(&current)?),
        "Staging file replaced while downloading"
    );
    if let Some(source) = &file.source {
        file.stage
            .set_permissions(source.metadata()?.permissions())?;
    }
    file.stage.sync_all()?;
    let asset = &file.entry.asset;
    ensure!(
        matches_file(&file.path, asset.size, &asset.hash)?,
        "Final file checksum mismatch: {}",
        asset.name
    );
    FileIdentity::of(&file.stage)
}

fn stage_all(
    api: &Api,
    root: &Path,
    plan: &Plan,
    quiet: bool,
) -> Result<HashMap<usize, FileIdentity>> {
    let workers = rayon::current_num_threads().max(1);
    let resources = Resources::new(workers);
    let bar = progress(plan.stage_bytes, "Staging verified data", quiet);
    bar.set_style(
        ProgressStyle::with_template(
            "{msg} [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} {bytes_per_sec} ETA {eta}",
        )
        .expect("static progress template"),
    );
    let result = (|| -> Result<HashMap<usize, FileIdentity>> {
        let mut verified = HashMap::new();
        let mut ordered: Vec<_> = plan.changed.iter().collect();
        // Large files supply enough work immediately, rather than leaving a
        // serial multi-GiB tail when smaller files finish.
        ordered.sort_by_key(|file| std::cmp::Reverse(plan.entries[file.entry].asset.size));
        // Bound descriptors and admitted files independently of chunk count.
        // Parallel ranges are lazy: no unbounded per-chunk task queue is built.
        for batch in ordered.chunks(workers) {
            cancelled()?;
            let active: Vec<_> = batch
                .iter()
                .map(|file| prepare_stage(root, &plan.entries[file.entry], file))
                .collect::<Result<_>>()?;
            active
                .par_iter()
                .flat_map(|file| {
                    (0..file.entry.asset.chunks.len())
                        .into_par_iter()
                        .map(move |index| (file, index))
                })
                .try_for_each_init(
                    || vec![0u8; CHUNK_BUFFER],
                    |buffer, (file, index)| {
                        let fetched = stage_chunk(api, file, index, &resources, buffer)
                            .with_context(|| {
                                format!(
                                    "Staging {} chunk {index} (rerun the command to resume)",
                                    file.entry.asset.name
                                )
                            })?;
                        let chunk = &file.entry.asset.chunks[index];
                        crate::context::RunContext::current().cancel.completed(
                            u64::try_from(chunk.size)?,
                            matches!(file.plan.chunks[index].source, ChunkSource::Network),
                            fetched,
                        );
                        bar.inc(u64::try_from(chunk.decoded_size)?);
                        Ok::<_, anyhow::Error>(())
                    },
                )?;
            let finished: Vec<_> = active
                .par_iter()
                .map(|file| Ok((file.plan.entry, finish_stage(file, &resources)?)))
                .collect::<Result<_>>()?;
            verified.extend(finished);
            // All producers and chunk jobs are joined before these files close.
        }
        Ok(verified)
    })();
    bar.finish_and_clear();
    result
}

pub fn apply(api: &Api, root: &Path, plan: &Plan, version: &str, quiet: bool) -> Result<()> {
    let available = fs2::available_space(root)?;
    // Conservative: a full staged copy of every changed file, plus metadata headroom.
    ensure!(
        available >= plan.stage_bytes.saturating_add(64 * 1024 * 1024),
        "Insufficient free space: need {} staged bytes plus 64 MiB; have {available}",
        plan.stage_bytes
    );
    let staged = crate::context::RunContext::current()
        .cancel
        .staging(plan.download_bytes, || stage_all(api, root, plan, quiet))?;
    cancelled()?;
    // Detect a release change before committing any of the staged game files.
    ensure!(
        api.latest()?.0.tag == version,
        "Official release changed while downloading; rerun the command"
    );
    // Reject stages modified after their joined whole-file verification before
    // ANY destination is replaced. Planned identities are never checksum proof.
    for file in &plan.changed {
        let asset = &plan.entries[file.entry].asset;
        let stage = open_existing(&stage_path(root, &asset.name, &asset.hash)?)?;
        let expected = *staged
            .get(&file.entry)
            .context("Missing staged verification")?;
        ensure!(
            identity(stage.as_ref())? == Some(expected),
            "Staged file changed after verification: {}; rerun the command",
            asset.name
        );
    }
    crate::ensure_game_closed()?;
    // Every replacement is checksum-verified before ANY destination is replaced.
    for file in &plan.changed {
        cancelled()?;
        let asset = &plan.entries[file.entry].asset;
        let source = stage_path(root, &asset.name, &asset.hash)?;
        let destination = game_path(root, &asset.name)?;
        fs::create_dir_all(destination.parent().context("No destination directory")?)?;
        game_path(root, &asset.name)?;
        fs::rename(&source, &destination)?;
        sync_parent(&destination)?;
    }
    // Verify the entire selected installation, including previously unchanged files.
    let bar = progress(plan.entries.len() as u64, "Verifying installation", quiet);
    let control = crate::context::RunContext::current().cancel;
    let verify = || -> Result<()> {
        plan.entries.par_iter().try_for_each(|entry| {
            let asset = &entry.asset;
            ensure!(
                matches_file(&game_path(root, &asset.name)?, asset.size, &asset.hash)?,
                "Post-update integrity failure: {}",
                asset.name
            );
            bar.inc(1);
            control.scanned(u64::try_from(asset.size)?);
            Ok(())
        })
    };
    let verified = control.scanning(plan.total_bytes, verify);
    bar.finish_and_clear();
    verified?;
    cancelled()?;
    write_metadata(root, plan, version)?;
    Ok(())
}

fn write_metadata(root: &Path, plan: &Plan, version: &str) -> Result<()> {
    // Preserve unknown config keys and sections; repair recreates a missing or damaged
    // [General] section so a broken file system state cannot block future runs.
    let path = game_path(root, "config.ini")?;
    let config = match fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    let config = upsert_general(
        &config,
        &[
            ("game_version", version),
            ("channel", "1"),
            ("sub_channel", "0"),
        ],
    );
    let mut package = Vec::new();
    for entry in &plan.entries {
        let asset = &entry.asset;
        if ["pkg_version", "config.ini"].contains(&asset.name.as_str()) {
            continue;
        }
        serde_json::to_writer(
            &mut package,
            &serde_json::json!({"remoteName": asset.name, "md5": asset.hash, "fileSize": asset.size}),
        )?;
        package.push(b'\n');
    }
    // Launcher metadata is published only after successful installation verification.
    atomic_write(root, "pkg_version", &package)?;
    atomic_write(root, "config.ini", config.as_bytes())?;
    Ok(())
}

fn upsert_general(config: &str, values: &[(&str, &str)]) -> String {
    let mut lines = Vec::new();
    let mut done = vec![false; values.len()];
    let mut general = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if general {
                push_missing_tail(&mut lines, values, &mut done);
            }
            general = trimmed.eq_ignore_ascii_case("[General]");
        }
        let mut replaced = false;
        if general
            && let Some((name, _)) = trimmed.split_once('=')
            && let Some(index) = values
                .iter()
                .position(|(key, _)| name.trim().eq_ignore_ascii_case(key))
        {
            lines.push(format!("{}={}", values[index].0, values[index].1));
            done[index] = true;
            replaced = true;
        }
        if !replaced {
            lines.push(line.to_owned());
        }
    }
    if general {
        push_missing_tail(&mut lines, values, &mut done);
    }
    if done.iter().any(|complete| !complete) {
        lines.push("[General]".to_owned());
        push_missing(&mut lines, values, &mut done);
    }
    lines.join("\n") + "\n"
}

// Keep restored keys inside their section instead of after its trailing blank line.
fn push_missing_tail(lines: &mut Vec<String>, values: &[(&str, &str)], done: &mut [bool]) {
    let blanks = lines
        .iter()
        .rev()
        .take_while(|line| line.trim().is_empty())
        .count();
    let mut tail = lines.split_off(lines.len() - blanks);
    push_missing(lines, values, done);
    lines.append(&mut tail);
}

fn push_missing(lines: &mut Vec<String>, values: &[(&str, &str)], done: &mut [bool]) {
    for (index, (key, value)) in values.iter().enumerate() {
        if !done[index] {
            lines.push(format!("{key}={value}"));
            done[index] = true;
        }
    }
}
