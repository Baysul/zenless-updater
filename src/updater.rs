use crate::{
    api::Api,
    cancelled,
    context::{RunContext, parallel, parallel_map},
    files::{
        FileIdentity, STATE, atomic_write, game_path, identity, matches_chunk, metadata,
        open_existing, open_stage, safe_path, stage_path, sync_directory, try_reflink,
    },
    hashing::{Hasher, Md5, Range, hex},
    install,
    installed::Layout,
    manifest::{Asset, Category, Entry, Package, validate_entries},
    terminal::bar_target,
    transfer::{self, Buffers, Resources},
    workers::Workers,
};
use anyhow::{Context, Result, ensure};
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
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
    // Builds can also carry variants, such as "mini-en-us", that no category owns.
    let official: HashSet<_> = categories
        .iter()
        .map(|category| category.matching_field.as_str())
        .collect();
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
            if field != "game" && !official.contains(field.as_str()) {
                return false;
            }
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
fn record_voices(root: &Path, voices: &[String]) -> Result<()> {
    if voices.is_empty() {
        return Ok(());
    }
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
fn recorded_files(root: &Path) -> Result<Option<HashSet<String>>> {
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

/// What repair may restore, decided from local records before any manifest is fetched.
pub struct RepairScope {
    /// Official packages that could be selected. The rest never need their manifests.
    pub packages: Vec<Package>,
    base: HashSet<String>,
    recorded: Option<HashSet<String>>,
}

pub fn repair_scope(
    root: &Path,
    packages: Vec<Package>,
    categories: &[Category],
    voices: &[String],
) -> Result<RepairScope> {
    let recorded = recorded_files(root)?;
    let base = categories
        .iter()
        .filter(|category| {
            category
                .scenarios
                .iter()
                .any(|scenario| scenario == "CATEGORY_SCENARIO_BASE")
        })
        .map(|category| category.matching_field.clone())
        .collect();
    for category in categories {
        ensure!(
            packages
                .iter()
                .any(|package| package.category_id == category.id),
            "Missing official category {}",
            category.id
        );
    }
    let wanted = if voices.is_empty() {
        repairable_voices(root, recorded.as_ref())?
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
    let packages = packages
        .into_iter()
        .filter(|package| {
            let field = package.matching_field.as_str();
            allowed.contains(field)
                && voice_category(field).is_none_or(|(language, _)| wanted.contains(language))
        })
        .collect();
    Ok(RepairScope {
        packages,
        base,
        recorded,
    })
}

/// Repair keeps base categories, then adds any optional group or voice pack that local
/// records or leftover files mark as installed, so wholly deleted groups come back.
pub fn select_repair(
    root: &Path,
    scope: &RepairScope,
    packages: Vec<(Package, Vec<Entry>)>,
    full: bool,
) -> Result<Selection> {
    let mut selected = Vec::new();
    let mut entries = Vec::new();
    let mut restored = Vec::new();
    for (package, group) in packages {
        let field = package.matching_field.as_str();
        let evidence = if field == "game" {
            Evidence::Present
        } else {
            group_evidence(root, &group, scope.recorded.as_ref())?
        };
        let required = full
            || field == "game"
            || scope.base.contains(field)
            || evidence != Evidence::Absent
            || matches!(voice_category(field), Some((_, None)));
        if !required {
            continue;
        }
        if evidence != Evidence::Present {
            restored.push(Group {
                name: field.to_owned(),
                files: group.len(),
                bytes: group.iter().map(|entry| entry.asset.size).sum(),
            });
        }
        entries.extend(group);
        selected.push(package);
    }
    validate_entries(&mut entries)?;
    Ok(Selection {
        packages: selected,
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
    Original(u64),
    Network,
}

pub struct ChunkPlan {
    pub source: ChunkSource,
    pub old_offset: Option<u64>,
}

pub struct FilePlan {
    pub entry: usize,
    pub chunks: Vec<ChunkPlan>,
    pub source_identity: Option<FileIdentity>,
    pub stage_identity: Option<FileIdentity>,
    /// Another file shares the stage's data, so reusing it takes a copy.
    pub stage_shared: bool,
}

pub struct Plan {
    pub entries: Vec<Entry>,
    pub changed: Vec<FilePlan>,
    /// For each entry, the installed file that matched its checksum, if it did.
    pub intact: Vec<Option<FileIdentity>>,
    pub changes: Vec<Change>,
    pub download_bytes: u64,
    pub stage_bytes: u64,
    /// Space that staging still needs: all changed files, less what is already staged.
    pub space_bytes: u64,
    pub total_bytes: u64,
}

pub fn progress(total: u64, message: &str, quiet: bool) -> ProgressBar {
    let bar = if quiet {
        ProgressBar::hidden()
    } else {
        ProgressBar::with_draw_target(Some(total), bar_target())
    };
    bar.set_style(
        ProgressStyle::with_template("{msg} [{wide_bar:.cyan/blue}] {pos}/{len} {elapsed_precise}")
            .expect("static progress template"),
    );
    bar.set_message(message.to_owned());
    bar
}

/// Compare the `selected` entries with their official size and checksum. `report` receives
/// each entry's index and the identity of the installed file if it matches. The identity
/// is from before hashing, so a file written to since then no longer has it.
fn compare_files(
    root: &Path,
    entries: &[Entry],
    mut selected: Vec<usize>,
    workers: Workers,
    report: impl Fn(usize, Option<FileIdentity>) -> Result<()> + Sync,
) -> Result<()> {
    if workers.lanes > 1 {
        // Largest first, so no big file is left to run alone at the end. A single lane
        // means a hard disk, where neighboring names are more likely to be close together.
        selected.sort_by_key(|index| Reverse(entries[*index].asset.size));
    }
    parallel(workers.jobs, selected.into_iter(), |queue| {
        Hasher::new(workers.lanes).run(
            || {
                while let Some(index) = queue.next() {
                    cancelled()?;
                    let asset = &entries[index].asset;
                    let path = game_path(root, &asset.name)?;
                    if metadata(&path)?.is_some_and(|meta| meta.len() == asset.size) {
                        let file = Arc::new(File::open(path)?);
                        let identity = FileIdentity::of(&file)?;
                        let range = Range {
                            file: Arc::clone(&file),
                            offset: 0,
                            length: asset.size,
                        };
                        return Ok(Some(((index, file, identity), range)));
                    }
                    report(index, None)?;
                }
                Ok(None)
            },
            |(index, file, identity), digest| {
                let asset = &entries[index].asset;
                // The size again: bytes appended while hashing are not in the digest.
                let matches = digest == Some(asset.hash) && file.metadata()?.len() == asset.size;
                report(index, matches.then_some(identity))
            },
        )
    })
}

/// Find a verified local source for each chunk: the stage first, then the offset the
/// installed release used, then the same offset in the installed file.
fn locate_chunks(
    hasher: &mut Hasher,
    asset: &Asset,
    stage: Option<&Arc<File>>,
    original: Option<&Arc<File>>,
    old_offsets: &[Option<u64>],
) -> Result<Vec<ChunkSource>> {
    let mut sources = vec![ChunkSource::Network; asset.chunks.len()];
    let mut search = |file: Option<&Arc<File>>,
                      candidate: &dyn Fn(usize) -> Option<ChunkSource>| {
        let Some(file) = file else { return Ok(()) };
        let candidates: Vec<_> = sources
            .iter()
            .enumerate()
            .filter(|(_, source)| matches!(source, ChunkSource::Network))
            .filter_map(|(index, _)| Some((index, candidate(index)?)))
            .collect();
        let mut candidates = candidates.into_iter();
        hasher.run(
            || {
                Ok(candidates.next().map(|(index, source)| {
                    let chunk = &asset.chunks[index];
                    let range = Range {
                        file: Arc::clone(file),
                        offset: match source {
                            ChunkSource::Original(offset) => offset,
                            _ => chunk.offset,
                        },
                        length: u64::from(chunk.decoded_size),
                    };
                    ((index, source), range)
                }))
            },
            |(index, source), digest| {
                if digest == Some(asset.chunks[index].hash) {
                    sources[index] = source;
                }
                Ok(())
            },
        )
    };
    search(stage, &|_| Some(ChunkSource::Stage))?;
    search(original, &|index| {
        old_offsets[index]
            .filter(|offset| *offset != asset.chunks[index].offset)
            .map(ChunkSource::Original)
    })?;
    search(original, &|index| {
        Some(ChunkSource::Original(asset.chunks[index].offset))
    })?;
    Ok(sources)
}

fn plan_file(
    root: &Path,
    index: usize,
    asset: &Asset,
    old: Option<&Asset>,
    hasher: &mut Hasher,
) -> Result<(FilePlan, Change)> {
    let original = open_existing(&game_path(root, &asset.name)?)?.map(Arc::new);
    let stage = open_existing(&stage_path(root, &asset.name, &asset.hash)?)?.map(Arc::new);
    let source_identity = identity(original.as_deref())?;
    let stage_identity = identity(stage.as_deref())?;
    let stage_shared = match &stage {
        Some(stage) => stage.metadata()?.nlink() > 1,
        None => false,
    };
    let mut old_chunks: HashMap<(Md5, u32), u64> = HashMap::new();
    for chunk in old.into_iter().flat_map(|old| &old.chunks) {
        old_chunks
            .entry((chunk.hash, chunk.decoded_size))
            .or_insert(chunk.offset);
    }
    let old_offsets: Vec<_> = asset
        .chunks
        .iter()
        .map(|chunk| old_chunks.get(&(chunk.hash, chunk.decoded_size)).copied())
        .collect();
    let sources = locate_chunks(
        hasher,
        asset,
        stage.as_ref(),
        original.as_ref(),
        &old_offsets,
    )?;
    let download_bytes = asset
        .chunks
        .iter()
        .zip(&sources)
        .filter(|(_, source)| matches!(source, ChunkSource::Network))
        .map(|(chunk, _)| u64::from(chunk.size))
        .sum();
    Ok((
        FilePlan {
            entry: index,
            chunks: sources
                .into_iter()
                .zip(old_offsets)
                .map(|(source, old_offset)| ChunkPlan { source, old_offset })
                .collect(),
            source_identity,
            stage_identity,
            stage_shared,
        },
        Change {
            path: asset.name.clone(),
            missing: original.is_none(),
            size: asset.size,
            download_bytes,
        },
    ))
}

/// Compare the installation with `entries` and plan every changed file. `old_layout` is
/// asked for the installed release's layout only when a changed file could reuse it.
pub fn scan(
    root: &Path,
    entries: Vec<Entry>,
    workers: Workers,
    quiet: bool,
    old_layout: impl FnOnce(&HashSet<&str>) -> Result<Option<Layout>>,
) -> Result<(Plan, Option<Layout>)> {
    let total_bytes = entries.iter().try_fold(0u64, |total, entry| {
        total
            .checked_add(entry.asset.size)
            .context("Selected installation size overflow")
    })?;
    let bar = progress(entries.len() as u64, "Checking files", quiet);
    let control = RunContext::current().cancel;
    let finished = |index: usize| {
        bar.inc(1);
        control.scanned(entries[index].asset.size);
    };
    let result = control.scanning(total_bytes, || {
        let intact = Mutex::new(vec![None; entries.len()]);
        let all = (0..entries.len()).collect();
        compare_files(root, &entries, all, workers, |index, identity| {
            if identity.is_some() {
                lock(&intact)[index] = identity;
                finished(index);
            }
            Ok(())
        })?;
        let intact = intact.into_inner().unwrap_or_else(PoisonError::into_inner);
        let changed: Vec<usize> = (0..entries.len())
            .filter(|index| intact[*index].is_none())
            .collect();
        let mut existing = HashSet::new();
        for index in &changed {
            cancelled()?;
            let name = entries[*index].asset.name.as_str();
            if metadata(&game_path(root, name)?)?.is_some() {
                existing.insert(name);
            }
        }
        let layout = if existing.is_empty() {
            None
        } else {
            old_layout(&existing)?
        };
        let old_assets: HashMap<_, _> = layout
            .iter()
            .flat_map(|layout| &layout.assets)
            .map(|asset| (asset.name.as_str(), asset))
            .collect();
        let planned = parallel_map(
            workers.jobs,
            &changed,
            || Hasher::new(workers.lanes),
            |hasher, index| {
                let asset = &entries[*index].asset;
                let old = old_assets.get(asset.name.as_str()).copied();
                let plan = plan_file(root, *index, asset, old, hasher)?;
                finished(*index);
                Ok(plan)
            },
        )?;
        Ok::<_, anyhow::Error>((planned, intact, layout))
    });
    bar.finish_and_clear();
    let (planned, intact, layout) = result?;
    let (files, changes): (Vec<_>, Vec<_>) = planned.into_iter().unzip();
    let reused: u64 = files
        .iter()
        .filter(|file| !file.stage_shared)
        .flat_map(|file| entries[file.entry].asset.chunks.iter().zip(&file.chunks))
        .filter(|(_, planned)| matches!(planned.source, ChunkSource::Stage))
        .map(|(chunk, _)| u64::from(chunk.decoded_size))
        .sum();
    let stage_bytes: u64 = changes.iter().map(|c| c.size).sum();
    let plan = Plan {
        download_bytes: changes.iter().map(|c| c.download_bytes).sum(),
        stage_bytes,
        space_bytes: stage_bytes - reused,
        total_bytes,
        entries,
        changed: files,
        intact,
        changes,
    };
    Ok((plan, layout))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
    stage: Arc<File>,
    contents: StageContents,
    source_unchanged: bool,
    /// Chunks not yet staged. The worker that stages the last one finishes the file.
    remaining: AtomicUsize,
}

fn should_reflink(entry: &Entry, plan: &FilePlan, source_size: u64) -> bool {
    let reusable =
        entry
            .asset
            .chunks
            .iter()
            .zip(&plan.chunks)
            .filter(|(chunk, planned)| {
                matches!(planned.source, ChunkSource::Original(offset) if offset == chunk.offset)
            })
            .map(|(chunk, _)| u64::from(chunk.decoded_size))
            .sum::<u64>();
    let clone_size = source_size.max(entry.asset.size);
    // A conservative starting policy, not a measured optimum: amortize clone
    // setup, and avoid seeding mostly overwritten or immediately discarded data.
    reusable >= 1024 * 1024 && reusable >= clone_size.div_ceil(2)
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
    let (stage, leftover) = open_stage(&path)?;
    let contents = if leftover.is_some() {
        StageContents::Resumed {
            unchanged: leftover == plan.stage_identity,
        }
    } else if let Some(source) = &source
        && source_unchanged
        && should_reflink(entry, plan, source.metadata()?.len())
        && try_reflink(source, &stage)
            .with_context(|| format!("Preparing reflink stage for {}", asset.name))?
    {
        StageContents::Cloned
    } else {
        StageContents::Empty
    };
    // Clone the empty stage before sizing it: an unaligned source EOF can make
    // FICLONE fail if the destination was already extended beyond that EOF.
    if stage.metadata()?.len() != asset.size {
        stage.set_len(asset.size)?;
    }
    Ok(StagedFile {
        entry,
        plan,
        path,
        source,
        stage: Arc::new(stage),
        contents,
        source_unchanged,
        remaining: AtomicUsize::new(asset.chunks.len()),
    })
}

// Returns true only when a verified chunk actually came from the network.
fn stage_chunk(
    api: &Api,
    file: &StagedFile<'_>,
    index: usize,
    resources: &Resources,
    buffers: &mut Buffers,
) -> Result<bool> {
    RunContext::current().cancel.checkpoint()?;
    let chunk = &file.entry.asset.chunks[index];
    let planned = &file.plan.chunks[index];
    let check_stage = match file.contents {
        StageContents::Empty => false,
        // A clone is unverified: hash every target range before leaving it alone.
        StageContents::Cloned => true,
        // Planning has just hashed this chunk, and the finished file is hashed again.
        StageContents::Resumed { unchanged: true }
            if matches!(planned.source, ChunkSource::Stage) =>
        {
            return Ok(false);
        }
        StageContents::Resumed { unchanged } => !unchanged,
    };
    if check_stage {
        let _processing = resources.processing()?;
        if matches_chunk(
            &file.stage,
            chunk.offset,
            u64::from(chunk.decoded_size),
            &chunk.hash,
            &mut buffers.output,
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
        let _processing = resources.processing()?;
        let mut copy =
            |offset| transfer::copy_local(source, &file.stage, chunk, offset, &mut buffers.output);
        if copy(offset)? || (offset != chunk.offset && copy(chunk.offset)?) {
            return Ok(false);
        }
    }
    api.stream_chunk(&file.entry.download, chunk, &file.stage, resources, buffers)?;
    Ok(true)
}

/// Hands out chunks file by file and finishes each file once its last chunk is staged.
/// Files are opened only as workers reach them, which bounds open descriptors.
struct Stager<'a> {
    root: &'a Path,
    plan: &'a Plan,
    lanes: usize,
    resources: Resources,
    pending: Mutex<Pending<'a>>,
    /// Completely staged and synchronized files that still need verification.
    synced: Mutex<Vec<(Arc<StagedFile<'a>>, FileIdentity)>>,
    hasher: Mutex<Hasher>,
    verified: Mutex<HashMap<usize, FileIdentity>>,
}

struct Pending<'a> {
    files: std::vec::IntoIter<&'a FilePlan>,
    current: Option<(Arc<StagedFile<'a>>, std::ops::Range<usize>)>,
}

impl<'a> Stager<'a> {
    /// The next chunk to stage. A file without chunks is returned once, with none.
    #[allow(clippy::type_complexity)]
    fn next_chunk(&self) -> Result<Option<(Arc<StagedFile<'a>>, Option<usize>)>> {
        let mut pending = lock(&self.pending);
        loop {
            if let Some((file, chunks)) = &mut pending.current
                && let Some(index) = chunks.next()
            {
                return Ok(Some((Arc::clone(file), Some(index))));
            }
            cancelled()?;
            pending.current = None;
            let Some(plan) = pending.files.next() else {
                return Ok(None);
            };
            let entry = &self.plan.entries[plan.entry];
            let file = Arc::new(prepare_stage(self.root, entry, plan)?);
            if plan.chunks.is_empty() {
                return Ok(Some((file, None)));
            }
            pending.current = Some((file, 0..plan.chunks.len()));
        }
    }

    /// Synchronize a file whose chunks are all staged, then queue it for verification.
    fn complete(&self, file: Arc<StagedFile<'a>>) -> Result<()> {
        let processing = self.resources.processing()?;
        if let Some(source) = &file.source {
            file.stage
                .set_permissions(source.metadata()?.permissions())?;
        }
        file.stage.sync_all()?;
        let identity = FileIdentity::of(&file.stage)?;
        drop(processing);
        lock(&self.synced).push((file, identity));
        self.verify(self.lanes)
    }

    /// Verify the queued files once at least `minimum` of them can share the hash lanes.
    fn verify(&self, minimum: usize) -> Result<()> {
        if lock(&self.synced).len() < minimum {
            return Ok(());
        }
        // Take files only once the hasher is free. Workers with a full queue wait here
        // rather than opening more files, which bounds how many are open.
        let mut hasher = lock(&self.hasher);
        let mut synced = {
            let mut synced = lock(&self.synced);
            if synced.len() < minimum {
                return Ok(());
            }
            std::mem::take(&mut *synced).into_iter()
        };
        let _processing = self.resources.processing()?;
        hasher.run(
            || {
                Ok(synced.next().map(|(file, identity)| {
                    let range = Range {
                        file: Arc::clone(&file.stage),
                        offset: 0,
                        length: file.entry.asset.size,
                    };
                    ((file, identity), range)
                }))
            },
            |(file, identity), digest| {
                let asset = &file.entry.asset;
                ensure!(
                    digest == Some(asset.hash) && identity.length() == asset.size,
                    "Final file checksum mismatch: {}",
                    asset.name
                );
                let current = open_existing(&file.path)?.context("Staging file disappeared")?;
                ensure!(
                    FileIdentity::of(&file.stage)? == identity
                        && FileIdentity::of(&current)? == identity,
                    "Staging file changed while verifying: {}",
                    asset.name
                );
                lock(&self.verified).insert(file.plan.entry, identity);
                Ok(())
            },
        )
    }
}

fn stage_all(
    api: &Api,
    root: &Path,
    plan: &Plan,
    workers: Workers,
    quiet: bool,
) -> Result<HashMap<usize, FileIdentity>> {
    let bar = progress(plan.stage_bytes, "Staging verified data", quiet);
    bar.set_style(
        ProgressStyle::with_template(
            "{msg} [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} {bytes_per_sec} ETA {eta}",
        )
        .expect("static progress template"),
    );
    let mut ordered: Vec<_> = plan.changed.iter().collect();
    // Large files first, so their final checks do not all fall at the very end.
    ordered.sort_by_key(|file| Reverse(plan.entries[file.entry].asset.size));
    let stager = Stager {
        root,
        plan,
        lanes: workers.lanes,
        resources: Resources::new(workers.jobs),
        pending: Mutex::new(Pending {
            files: ordered.into_iter(),
            current: None,
        }),
        synced: Mutex::new(Vec::new()),
        hasher: Mutex::new(Hasher::new(workers.lanes)),
        verified: Mutex::new(HashMap::with_capacity(plan.changed.len())),
    };
    let control = RunContext::current().cancel;
    let result = parallel(workers.transfers, std::iter::repeat(()), |running| {
        let mut buffers = Buffers::new();
        // The endless iterator ends for every worker as soon as one of them fails.
        while running.next().is_some()
            && let Some((file, index)) = stager.next_chunk()?
        {
            if let Some(index) = index {
                let fetched = stage_chunk(api, &file, index, &stager.resources, &mut buffers)
                    .with_context(|| {
                        format!(
                            "Staging {} chunk {index} (rerun the command to resume)",
                            file.entry.asset.name
                        )
                    })?;
                let chunk = &file.entry.asset.chunks[index];
                control.completed(
                    u64::from(chunk.size),
                    matches!(file.plan.chunks[index].source, ChunkSource::Network),
                    fetched,
                );
                bar.inc(u64::from(chunk.decoded_size));
                if file.remaining.fetch_sub(1, Ordering::AcqRel) > 1 {
                    continue;
                }
            }
            stager.complete(file)?;
        }
        // Whoever completes a file comes through here afterwards, so none are missed.
        if running.next().is_some() {
            stager.verify(1)?;
        }
        Ok(())
    });
    bar.finish_and_clear();
    result?;
    Ok(stager
        .verified
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner))
}

/// Prove that the whole selected installation is correct after replacing files. Files the
/// scan found correct are hashed again only if anything about them changed since.
fn verify_installed(root: &Path, plan: &Plan, workers: Workers, quiet: bool) -> Result<()> {
    let mut suspects = Vec::new();
    let mut bytes = 0;
    for (index, (entry, intact)) in plan.entries.iter().zip(&plan.intact).enumerate() {
        cancelled()?;
        let current = metadata(&game_path(root, &entry.asset.name)?)?;
        if intact.is_none() || *intact != current.as_ref().map(FileIdentity::from) {
            suspects.push(index);
            bytes += entry.asset.size;
        }
    }
    let bar = progress(suspects.len() as u64, "Verifying installation", quiet);
    let control = RunContext::current().cancel;
    let verified = control.scanning(bytes, || {
        compare_files(root, &plan.entries, suspects, workers, |index, identity| {
            let asset = &plan.entries[index].asset;
            ensure!(
                identity.is_some(),
                "Post-update integrity failure: {}",
                asset.name
            );
            bar.inc(1);
            control.scanned(asset.size);
            Ok(())
        })
    });
    bar.finish_and_clear();
    verified
}

pub fn available_space(root: &Path) -> Result<u64> {
    // A new game folder does not exist yet, but its nearest existing parent does.
    let existing = root.ancestors().find(|path| path.exists());
    fs2::available_space(existing.context("No parent directory")?).context("Reading free space")
}

/// Changed files are staged as full copies before any is replaced, so all of them must
/// fit at once, with some headroom for metadata.
pub fn ensure_space(plan: &Plan, available: u64) -> Result<()> {
    ensure!(
        available >= plan.space_bytes.saturating_add(64 * 1024 * 1024),
        "Insufficient free space: need {} MiB; have {} MiB",
        plan.space_bytes.div_ceil(1024 * 1024) + 64,
        available / (1024 * 1024)
    );
    Ok(())
}

/// What `apply` turns the game directory into.
pub struct Target<'a> {
    pub root: &'a Path,
    pub version: &'a str,
    /// Languages to add to the voice lists.
    pub voices: &'a [String],
    /// Set for a new install: whether it includes every optional category.
    pub new_install: Option<bool>,
}

pub fn apply(
    api: &Api,
    target: &Target<'_>,
    plan: &Plan,
    workers: Workers,
    quiet: bool,
) -> Result<()> {
    let root = target.root;
    let new_install = target.new_install.is_some();
    if new_install {
        install::make_room(root, plan)?;
    }
    ensure_space(plan, available_space(root)?)?;
    let staged = RunContext::current()
        .cancel
        .staging(plan.download_bytes, || {
            stage_all(api, root, plan, workers, quiet)
        })?;
    cancelled()?;
    if new_install {
        // Again, because files may have been added during a download that took hours.
        install::ensure_unused(root)?;
    } else {
        // Detect a release change before committing any of the staged game files.
        ensure!(
            api.branch()?.tag == target.version,
            "Official release changed while downloading; rerun the command"
        );
    }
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
        if new_install {
            ensure_as_approved(root, asset, file)?;
        }
    }
    crate::ensure_closed(root, new_install)?;
    if new_install {
        install::begin(root)?;
    }
    // Every replacement is checksum-verified before ANY destination is replaced.
    let mut directories = BTreeSet::from([safe_path(root, &PathBuf::from(STATE).join("staging"))?]);
    let replaced = plan.changed.iter().try_for_each(|file| -> Result<()> {
        cancelled()?;
        let asset = &plan.entries[file.entry].asset;
        let source = stage_path(root, &asset.name, &asset.hash)?;
        let destination = game_path(root, &asset.name)?;
        fs::create_dir_all(destination.parent().context("No destination directory")?)?;
        game_path(root, &asset.name)?;
        if new_install {
            ensure_as_approved(root, asset, file)?;
        }
        fs::rename(&source, &destination)?;
        // Its parents too, because they may be new as well.
        let parents = destination.ancestors().skip(1);
        directories.extend(
            parents
                .take_while(|path| path.starts_with(root))
                .map(Path::to_owned),
        );
        Ok(())
    });
    // One synchronization per directory makes all of its renames durable, also after an
    // interruption: the next run sees finished files as correct and will not revisit them.
    // A crash before this leaves each file whole, old or new, and the version unchanged.
    let synchronized = directories
        .iter()
        .try_for_each(|directory| sync_directory(directory));
    replaced?;
    synchronized?;
    verify_installed(root, plan, workers, quiet)?;
    cancelled()?;
    write_metadata(target, plan)?;
    // The install is complete, so a problem with cleaning up must not make it look failed.
    if new_install && let Err(error) = install::clean_up(root, plan) {
        notice!("warning: could not clean up after the install: {error:#}");
    }
    Ok(())
}

/// Nothing may be replaced in a new game folder that was not there, exactly as it is now,
/// when the install was approved.
fn ensure_as_approved(root: &Path, asset: &Asset, file: &FilePlan) -> Result<()> {
    let current = metadata(&game_path(root, &asset.name)?)?;
    ensure!(
        current.as_ref().map(FileIdentity::from) == file.source_identity,
        "{} was added or changed in the game folder during the download; move it away and rerun the command",
        asset.name
    );
    Ok(())
}

/// `config.ini` comes last: its version says that everything else is in place.
fn write_metadata(target: &Target<'_>, plan: &Plan) -> Result<()> {
    let root = target.root;
    record_voices(root, target.voices)?;
    if let Some(full) = target.new_install {
        install::record_package_type(root, full)?;
    }
    // Preserve unknown config keys and sections; repair recreates a missing or damaged
    // [General] section so a broken file system state cannot block future runs.
    let path = game_path(root, "config.ini")?;
    ensure!(
        target.new_install.is_none() || metadata(&path)?.is_none(),
        "config.ini was added to the game folder during the install; move it away and rerun the command"
    );
    let config = match fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    let mut values = vec![
        ("game_version", target.version),
        ("channel", "1"),
        ("sub_channel", "0"),
    ];
    if target.new_install.is_some() {
        // What the official launcher writes for this game. Existing values are kept.
        values.push(("cps", "mihoyo"));
    }
    let config = upsert_general(&config, &values);
    let mut package = Vec::new();
    for entry in &plan.entries {
        let asset = &entry.asset;
        if ["pkg_version", "config.ini"].contains(&asset.name.as_str()) {
            continue;
        }
        serde_json::to_writer(
            &mut package,
            &serde_json::json!({"remoteName": asset.name, "md5": hex(&asset.hash), "fileSize": asset.size}),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Cancellation,
        manifest::{Chunk, Download},
    };
    use std::os::unix::fs::PermissionsExt;

    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("zenless-updater-{}-{name}", std::process::id()));
            fs::create_dir_all(path.join(STATE).join("staging")).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            fs::write(self.0.join(name), bytes).unwrap();
        }

        fn scan(
            &self,
            entries: Vec<Entry>,
            layout: impl FnOnce(&HashSet<&str>) -> Result<Option<Layout>>,
        ) -> Plan {
            scan(&self.0, entries, workers(), true, layout).unwrap().0
        }

        fn stage(&self, plan: &Plan) -> Result<HashMap<usize, FileIdentity>> {
            stage_all(&Api::new().unwrap(), &self.0, plan, workers(), true)
        }

        fn staged(&self, asset: &Asset) -> Vec<u8> {
            fs::read(stage_path(&self.0, &asset.name, &asset.hash).unwrap()).unwrap()
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn workers() -> Workers {
        Workers {
            jobs: 3,
            lanes: 5,
            transfers: 6,
        }
    }

    fn run(work: impl FnOnce()) {
        RunContext::new(Cancellation::default(), false).enter(work);
    }

    fn block(seed: u8, length: usize) -> Vec<u8> {
        (0..length)
            .map(|i| (i * 31 + usize::from(seed) * 7919).to_le_bytes()[usize::from(seed) % 2])
            .collect()
    }

    fn asset(name: &str, parts: &[&[u8]]) -> Asset {
        let mut offset = 0;
        let chunks = parts
            .iter()
            .map(|part| {
                let size = u32::try_from(part.len()).unwrap();
                let chunk = Chunk {
                    name: "chunk".into(),
                    hash: md5::compute(part).0,
                    offset,
                    size,
                    decoded_size: size,
                };
                offset += u64::from(size);
                chunk
            })
            .collect();
        Asset {
            name: name.to_owned(),
            hash: md5::compute(parts.concat()).0,
            size: offset,
            chunks,
        }
    }

    fn entry(asset: Asset) -> Entry {
        // Refused before any connection, so a test that needs the network fails instead.
        let download = Arc::new(Download {
            url_prefix: "https://example.invalid/".into(),
            url_suffix: String::new(),
            compression: 0,
            encryption: 0,
        });
        Entry { asset, download }
    }

    fn no_layout(_: &HashSet<&str>) -> Result<Option<Layout>> {
        panic!("no existing file changed, so the old layout is useless")
    }

    #[test]
    fn scan_reports_every_kind_of_damage_in_manifest_order() {
        run(|| {
            let root = Root::new("scan");
            let data = block(1, 100_000);
            let mut entries = Vec::new();
            for index in 0..60 {
                let name = format!("f{index:02}");
                let mut installed = data[index..].to_vec();
                entries.push(entry(asset(&name, &[&installed])));
                match index {
                    3 => installed[70_000] ^= 1,
                    20 => installed.push(0),
                    41 => drop(installed.pop()),
                    50 => continue,
                    _ => (),
                }
                root.write(&name, &installed);
            }
            entries.push(entry(asset("empty", &[])));
            root.write("empty", b"");
            let plan = root.scan(entries, |changed| {
                assert_eq!(*changed, HashSet::from(["f03", "f20", "f41"]));
                Ok(None)
            });
            let found: Vec<_> = plan
                .changes
                .iter()
                .map(|change| (change.path.as_str(), change.missing, change.download_bytes))
                .collect();
            let size = |index: u64| 100_000 - index;
            assert_eq!(
                found,
                [
                    ("f03", false, size(3)),
                    // Only a byte was added, so the original still supplies the chunk.
                    ("f20", false, 0),
                    ("f41", false, size(41)),
                    ("f50", true, size(50)),
                ]
            );
        });
    }

    #[test]
    fn staging_reuses_moved_chunks_resumes_and_finishes_every_file() {
        run(|| {
            let root = Root::new("stage");
            let parts: Vec<_> = (0..6).map(|i| block(i, 90_000 + usize::from(i))).collect();
            let part = |index: usize| parts[index].as_slice();
            root.write("moved", &parts[..4].concat());
            let old = asset("moved", &[part(0), part(1), part(2), part(3)]);
            let moved = asset("moved", &[part(2), part(0), part(3), part(1)]);
            // An interrupted stage holds one good chunk; the original holds the other.
            let resumed = asset("resumed", &[part(4), part(5)]);
            root.write("resumed", &[&vec![0; part(4).len()], part(5)].concat());
            let stage = stage_path(&root.0, "resumed", &resumed.hash).unwrap();
            fs::write(&stage, part(4)).unwrap();
            let mut entries = vec![entry(moved), entry(resumed)];
            entries.extend((0..20).map(|index| entry(asset(&format!("empty{index}"), &[]))));
            // More files than hash lanes, each recoverable from its own damaged original.
            for index in 0..40 {
                let name = format!("many{index}");
                root.write(&name, &[&part(0)[index..], b"tail"].concat());
                entries.push(entry(asset(&name, &[&part(0)[index..]])));
            }
            let plan = root.scan(entries, |changed| {
                assert!(changed.contains("moved"));
                Ok(Some(Layout {
                    assets: vec![old],
                    fetched: None,
                }))
            });
            assert_eq!((plan.changed.len(), plan.download_bytes), (62, 0));
            // Everything still has to be written, except the chunk that is already staged.
            let staged = part(4).len() as u64;
            assert_eq!(plan.space_bytes, plan.stage_bytes - staged);
            let verified = root.stage(&plan).unwrap();
            assert_eq!(verified.len(), 62);
            for file in &plan.changed {
                let asset = &plan.entries[file.entry].asset;
                let staged = root.staged(asset);
                assert_eq!(md5::compute(&staged).0, asset.hash, "{}", asset.name);
                assert_eq!(staged.len() as u64, asset.size);
            }
        });
    }

    /// A changed file whose first chunk only an interrupted stage holds, and whose second
    /// only the damaged original holds. Returns the entry and the path of its stage.
    fn interrupted(root: &Root, name: &str) -> (Entry, PathBuf) {
        let parts = [block(4, 90_000), block(5, 80_000)];
        let asset = asset(name, &[&parts[0], &parts[1]]);
        root.write(name, &[&vec![0; parts[0].len()], &*parts[1]].concat());
        let stage = stage_path(&root.0, name, &asset.hash).unwrap();
        fs::write(&stage, [&*parts[0], b"unfinished"].concat()).unwrap();
        (entry(asset), stage)
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn resuming_a_hard_linked_stage_leaves_the_other_file_alone() {
        run(|| {
            let root = Root::new("linked");
            let (entry, stage) = interrupted(&root, "game");
            let live = root.0.join("live");
            fs::hard_link(&stage, &live).unwrap();
            fs::set_permissions(&live, fs::Permissions::from_mode(0o640)).unwrap();
            let before = fs::read(&live).unwrap();
            let plan = root.scan(vec![entry], |_| Ok(None));
            // The linked stage still counts as downloaded data.
            assert_eq!(plan.download_bytes, 0);
            root.stage(&plan).unwrap();
            let asset = &plan.entries[0].asset;
            assert_eq!(md5::compute(root.staged(asset)).0, asset.hash);
            assert!(fs::read(&live).unwrap() == before, "the live file changed");
            assert_eq!(mode(&live), 0o640);
            let staging = fs::read_dir(stage.parent().unwrap()).unwrap();
            assert_eq!(staging.count(), 1, "a temporary copy was left behind");
        });
    }

    #[test]
    fn a_read_only_stage_can_be_resumed() {
        run(|| {
            let root = Root::new("readonly");
            let (entry, stage) = interrupted(&root, "game");
            // Finished stages take the permissions of the file they replace.
            for path in [&stage, &root.0.join("game")] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
            }
            let plan = root.scan(vec![entry], |_| Ok(None));
            assert_eq!(plan.download_bytes, 0);
            root.stage(&plan).unwrap();
            let asset = &plan.entries[0].asset;
            assert_eq!(md5::compute(root.staged(asset)).0, asset.hash);
            assert_eq!(mode(&stage), 0o444);
        });
    }

    #[test]
    fn a_hard_linked_temporary_file_is_replaced_not_truncated() {
        let root = Root::new("temporary");
        root.write("live", b"live");
        let temporary = root.0.join(STATE).join("metadata.tmp");
        fs::hard_link(root.0.join("live"), &temporary).unwrap();
        atomic_write(&root.0, "written", b"new").unwrap();
        assert_eq!(fs::read(root.0.join("live")).unwrap(), b"live");
        assert_eq!(fs::read(root.0.join("written")).unwrap(), b"new");
        assert!(!temporary.exists());
    }

    /// A small game whose files are already downloaded, as after an interrupted install.
    fn downloaded_game(root: &Root) -> Vec<Entry> {
        let data = block(6, 40_000);
        ["ZenlessZoneZero.exe", "Data/deep/file", "version_info"]
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let asset = asset(name, &[&data[index..]]);
                let stage = stage_path(&root.0, name, &asset.hash).unwrap();
                fs::write(stage, &data[index..]).unwrap();
                entry(asset)
            })
            .collect()
    }

    fn install(root: &Root, plan: &Plan) -> Result<()> {
        let target = Target {
            root: &root.0,
            version: "9.8.7",
            voices: &["ja-jp".to_owned()],
            new_install: Some(false),
        };
        apply(&Api::new().unwrap(), &target, plan, workers(), true)
    }

    #[test]
    fn an_install_puts_files_in_place_and_records_the_version() {
        run(|| {
            let root = Root::new("install");
            let staging = root.0.join(STATE).join("staging");
            let unused = staging.join(format!("{0}-{0}", "0123456789abcdef".repeat(2)));
            fs::write(&unused, "from another release").unwrap();
            fs::write(staging.join("notes"), "not ours").unwrap();
            let entries = downloaded_game(&root);
            let plan = root.scan(entries, no_layout);
            assert_eq!((plan.download_bytes, plan.space_bytes), (0, 0));
            install::ensure_unused(&root.0).unwrap();
            install::make_room(&root.0, &plan).unwrap();
            assert!(unused.exists(), "deleted although there is enough space");
            install(&root, &plan).unwrap();
            for entry in &plan.entries {
                let installed = fs::read(root.0.join(&entry.asset.name)).unwrap();
                assert_eq!(md5::compute(installed).0, entry.asset.hash);
            }
            let read = |name: &str| fs::read_to_string(root.0.join(name)).unwrap();
            let config = read("config.ini");
            for line in ["[General]", "game_version=9.8.7", "channel=1", "cps=mihoyo"] {
                assert!(config.lines().any(|found| found == line), "{config}");
            }
            assert_eq!(read(VOICE_LIST), "Japanese\r\n");
            assert_eq!(
                read("ZenlessZoneZero_Data/Persistent/KBasePackage"),
                r#"{"packageType":"BASE"}"#
            );
            assert_eq!(read("pkg_version").lines().count(), 3);
            assert!(!install::unfinished(&root.0).unwrap());
            let left: Vec<_> = fs::read_dir(staging)
                .unwrap()
                .map(|item| item.unwrap().file_name())
                .collect();
            assert_eq!(left, ["notes"]);
        });
    }

    #[test]
    fn an_install_never_replaces_a_file_that_appeared_meanwhile() {
        run(|| {
            let root = Root::new("appeared");
            let plan = root.scan(downloaded_game(&root), no_layout);
            root.write("version_info", b"mine");
            let error = install(&root, &plan).unwrap_err().to_string();
            assert!(error.contains("already contains the game"), "{error}");
            assert_eq!(fs::read(root.0.join("version_info")).unwrap(), b"mine");
            assert!(!root.0.join("ZenlessZoneZero.exe").exists());
            assert!(!install::unfinished(&root.0).unwrap());
        });
    }

    #[test]
    fn a_resumed_install_replaces_only_what_was_approved() {
        run(|| {
            let root = Root::new("approved");
            install::begin(&root.0).unwrap();
            root.write("version_info", b"approved for replacement");
            let plan = root.scan(downloaded_game(&root), |_| Ok(None));
            assert_eq!(plan.changes.iter().filter(|c| !c.missing).count(), 1);
            for (name, content) in [
                ("version_info", "another file"),
                ("ZenlessZoneZero.exe", "new"),
            ] {
                let before = fs::read(root.0.join(name)).ok();
                fs::remove_file(root.0.join(name)).ok();
                root.write(name, content.as_bytes());
                let error = install(&root, &plan).unwrap_err().to_string();
                assert!(error.contains("added or changed"), "{error}");
                assert_eq!(fs::read_to_string(root.0.join(name)).unwrap(), content);
                assert!(before.is_none_or(|before| before != content.as_bytes()));
                assert!(!root.0.join("Data").exists(), "published before refusing");
            }
        });
    }

    #[test]
    fn a_stage_that_shares_its_data_still_needs_space() {
        run(|| {
            let root = Root::new("shared");
            let entries = downloaded_game(&root);
            let asset = &entries[0].asset;
            let stage = stage_path(&root.0, &asset.name, &asset.hash).unwrap();
            let size = asset.size;
            fs::hard_link(&stage, root.0.join("link")).unwrap();
            let plan = root.scan(entries, no_layout);
            assert_eq!((plan.download_bytes, plan.space_bytes), (0, size));
        });
    }

    #[test]
    fn every_optional_category_excludes_variants_that_no_category_owns() {
        let root = Root::new("variants");
        let fields = ["game", "10103", "en-us", "mini-en-us", "en-us-extra"];
        let package = |field: &&str| -> Package {
            serde_json::from_value(serde_json::json!({
                "category_id": *field, "matching_field": *field,
                "manifest": {"id": "", "checksum": "", "compressed_size": "0", "uncompressed_size": "0"},
                "chunk_download": {"url_prefix": "", "compression": 0, "encryption": 0},
                "manifest_download": {"url_prefix": "", "compression": 0, "encryption": 0},
            }))
            .unwrap()
        };
        let categories: Vec<Category> = fields[..3]
            .iter()
            .map(|field| {
                serde_json::from_value(serde_json::json!({
                    "category_id": *field, "matching_field": *field, "scenarios": [],
                }))
                .unwrap()
            })
            .collect();
        let packages = fields.iter().map(package).collect();
        let voices = ["en-us".to_owned()];
        let selected = select_packages(&root.0, packages, &categories, true, &voices).unwrap();
        let selected: Vec<_> = selected.iter().map(|p| p.matching_field.as_str()).collect();
        assert_eq!(selected, fields[..3]);
    }

    #[test]
    fn voice_lists_are_not_touched_without_a_choice() {
        let root = Root::new("voices");
        let list = root.0.join(GAME_VOICE_LIST);
        fs::create_dir_all(list.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("elsewhere", &list).unwrap();
        record_voices(&root.0, &[]).unwrap();
        assert!(record_voices(&root.0, &["ja-jp".to_owned()]).is_err());
    }

    #[test]
    fn an_install_interrupted_between_files_continues_with_the_rest() {
        run(|| {
            let root = Root::new("halfway");
            let entries = downloaded_game(&root);
            install::begin(&root.0).unwrap();
            let asset = &entries[0].asset;
            let stage = stage_path(&root.0, &asset.name, &asset.hash).unwrap();
            fs::rename(stage, root.0.join(&asset.name)).unwrap();
            install::ensure_unused(&root.0).unwrap();
            let plan = root.scan(entries, no_layout);
            assert_eq!((plan.changed.len(), plan.download_bytes), (2, 0));
            assert!(plan.changes.iter().all(|change| change.missing));
        });
    }

    #[test]
    fn a_failed_chunk_stops_staging_and_is_reported() {
        run(|| {
            let root = Root::new("fail");
            let data = block(2, 50_000);
            let entries = (0..30)
                .map(|index| entry(asset(&format!("missing{index}"), &[&data[index..]])))
                .collect();
            let plan = root.scan(entries, no_layout);
            let error = format!("{:#}", root.stage(&plan).err().unwrap());
            assert!(error.contains("Non-official CDN URL refused"), "{error}");
        });
    }
}
