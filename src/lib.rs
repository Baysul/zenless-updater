//! Blocking client for installing, checking, updating and repairing the Global game.
//! Run it on a background thread in graphical applications. The caller owns its
//! cancellation handle and decides whether to approve the exact displayed plan.
macro_rules! notice {
    ($($arg:tt)*) => {
        crate::context::terminal_notice(format_args!($($arg)*))
    };
}

mod api;
mod context;
mod files;
mod hashing;
mod install;
mod installed;
mod manifest;
mod md5x16;
mod terminal;
#[cfg(test)]
mod tests;
mod transfer;
mod updater;
mod workers;

use anyhow::{Context, Result, bail, ensure};
pub use context::{Cancellation, DownloadProgress, ScanProgress};
use context::{RunContext, cancelled};
use serde::Serialize;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};
pub use updater::{Change, Group};

/// Installed when a new install names no voice language.
const DEFAULT_VOICE: &str = "en-us";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Check,
    Update,
    Repair,
    /// Download the whole game into a new or empty folder, or continue doing so.
    Install,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    pub game_dir: Option<PathBuf>,
    /// Files checked and chunks processed at once. Up to twice as many are downloaded.
    pub jobs: u8,
    pub full: bool,
    /// Voice languages to maintain. Empty keeps the installed ones, or installs English.
    pub voice: Vec<String>,
    /// Opt in to terminal progress bars and nonfatal diagnostics. Off by default.
    pub terminal_progress: bool,
}

impl Options {
    #[must_use]
    pub fn new(mode: Mode, game_dir: Option<PathBuf>) -> Self {
        Self {
            mode,
            game_dir,
            jobs: 4,
            full: false,
            voice: Vec::new(),
            terminal_progress: false,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=32).contains(&self.jobs),
            "jobs must be between 1 and 32"
        );
        ensure!(
            self.voice
                .iter()
                .all(|v| matches!(v.as_str(), "en-us" | "ja-jp" | "ko-kr" | "zh-cn")),
            "Unsupported voice language"
        );
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum Progress {
    Fetching,
    Checking {
        installed_version: Option<String>,
        latest_version: String,
        selected_manifests: usize,
        voice_packs: Vec<String>,
    },
    Applying,
}

#[derive(Clone, Debug)]
pub enum Outcome {
    Checked(Report),
    Applied(Report),
    Unchanged(Report),
    Declined(Report),
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    pub game_dir: PathBuf,
    pub installed_version: Option<String>,
    pub latest_version: String,
    pub needs_update: bool,
    pub metadata_problems: Vec<String>,
    pub restored_groups: Vec<Group>,
    pub selected_manifests: usize,
    pub voice_packs: Vec<String>,
    pub files_checked: usize,
    pub missing_files: usize,
    pub changed_files: usize,
    pub download_bytes: u64,
    /// Free space that staging still needs. Data staged by an interrupted run is not in it.
    pub staging_bytes: u64,
    pub selected_install_bytes: u64,
    pub changes: Vec<Change>,
}

/// What is installed, read from local records without hashing files or network access.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installation {
    pub version: Option<String>,
    /// Voice language codes such as `en-us`, in official order.
    pub voice_packs: Vec<String>,
}

/// Read the version and voice languages of an installation.
///
/// # Errors
/// Returns an error when the directory is not a Global installation or cannot be read.
pub fn installation(game_dir: Option<PathBuf>) -> Result<Installation> {
    let root = existing_directory(&game_directory(game_dir)?)?;
    let version = inspect_installation(&root, false)?.version;
    let voice_packs = updater::installed_voices(&root)?;
    Ok(Installation {
        version,
        voice_packs,
    })
}

/// A folder that the game can be installed into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallTarget {
    /// The folder is empty or does not exist yet.
    New,
    /// An earlier install did not finish. Installing again reuses what it downloaded.
    Unfinished,
}

/// Find out whether [`Mode::Install`] accepts a folder, without network access or changes.
///
/// # Errors
/// Returns an error when the directory holds the game or other files, or cannot be read.
pub fn install_target(game_dir: Option<PathBuf>) -> Result<InstallTarget> {
    install::target(&install::resolve(&game_directory(game_dir)?)?)
}

/// Ask the official service which Global version is current. Blocks on one small request.
///
/// # Errors
/// Returns network and response errors.
pub fn latest_version() -> Result<String> {
    RunContext::new(Cancellation::default(), false).enter(|| Ok(api::Api::new()?.branch()?.tag))
}

/// Check or maintain the selected installation. Check, decline and unchanged
/// outcomes never write files. Confirmation and progress run on the caller thread.
/// Cancellation is cooperative and cannot interrupt an in-flight blocking HTTP request.
///
/// # Errors
/// Returns validation, network, integrity, cancellation, locking, or callback errors.
pub fn run(
    options: Options,
    cancel: Cancellation,
    on_progress: impl FnMut(Progress),
    confirm: impl FnMut(&Report) -> Result<bool>,
) -> Result<Outcome> {
    options.validate()?;
    RunContext::new(cancel, options.terminal_progress).enter(|| {
        cancelled()?;
        perform(options, on_progress, confirm)
    })
}

fn perform(
    mut options: Options,
    mut progress: impl FnMut(Progress),
    mut confirm: impl FnMut(&Report) -> Result<bool>,
) -> Result<Outcome> {
    let install = options.mode == Mode::Install;
    let modifies = options.mode != Mode::Check;
    let root = target_directory(&mut options)?;
    let workers = workers::Workers::new(&root, usize::from(options.jobs));
    let reservation = if modifies {
        ensure_closed(&root, install)?;
        updater::existing_lock(&root)?
    } else {
        None
    };
    let local = local_state(&root, options.mode)?;

    progress(Progress::Fetching);
    cancelled()?;
    let api = api::Api::new()?;
    let (branch, build) = api.latest()?;
    let (packages, entries, restored_groups) =
        load_entries(&api, &root, build, &branch.categories, &options)?;
    let voice_packs = selected_voices(&packages);
    progress(Progress::Checking {
        installed_version: local.version.clone(),
        latest_version: branch.tag.clone(),
        selected_manifests: packages.len(),
        voice_packs: voice_packs.clone(),
    });
    cancelled()?;
    let (mut plan, layout) = updater::scan(
        &root,
        entries,
        workers,
        !options.terminal_progress,
        |changed| {
            let version = local.version.as_deref();
            let layout = installed_layout(&api, &root, &branch, &packages, version, changed)?;
            // Only a modifying run saves a fetched layout, which takes all of its assets.
            Ok(layout.map(|layout| {
                if modifies {
                    layout
                } else {
                    layout.only(changed)
                }
            }))
        },
    )?;
    let previous = local.version.clone().zip(layout.and_then(|layout| {
        let packages = layout.fetched?;
        Some((packages, layout.assets))
    }));
    let needs_update = local.version.as_deref() != Some(branch.tag.as_str())
        || !plan.changed.is_empty()
        || !local.problems.is_empty();
    let report = Report {
        game_dir: root.clone(),
        installed_version: local.version,
        latest_version: branch.tag.clone(),
        needs_update,
        metadata_problems: local.problems,
        restored_groups,
        selected_manifests: packages.len(),
        voice_packs,
        ..planned(&mut plan)
    };
    if install {
        install::ensure_room(&root, &plan)?;
    }
    finish(options.mode, report, &mut confirm, || {
        ensure_closed(&root, install)?;
        if install {
            // Files may have appeared while the plan was being made or confirmed.
            install::prepare(&root)?;
        }
        let _lock = updater::lock_for_apply(&root, reservation)?;
        progress(Progress::Applying);
        cancelled()?;
        ensure_closed(&root, install)?;
        if let Some((version, (packages, assets))) = previous {
            installed::remember(&root, &version, &packages, assets.iter());
        }
        let quiet = !options.terminal_progress;
        let target = updater::Target {
            root: &root,
            version: &branch.tag,
            voices: &options.voice,
            new_install: install.then_some(options.full),
        };
        updater::apply(&api, &target, &plan, workers, quiet)?;
        installed::remember(
            &root,
            &branch.tag,
            &packages,
            plan.entries.iter().map(|entry| &entry.asset),
        );
        // The approved version is complete either way, so this is only worth a mention.
        if install && api.branch().is_ok_and(|latest| latest.tag != branch.tag) {
            notice!("A newer version came out during the download; run update to get it.");
        }
        Ok(())
    })
}

/// The part of the report that comes from the plan. Moves the list of changes out of it.
fn planned(plan: &mut updater::Plan) -> Report {
    Report {
        files_checked: plan.entries.len(),
        missing_files: plan.changes.iter().filter(|c| c.missing).count(),
        changed_files: plan.changes.iter().filter(|c| !c.missing).count(),
        download_bytes: plan.download_bytes,
        staging_bytes: plan.space_bytes,
        selected_install_bytes: plan.total_bytes,
        changes: std::mem::take(&mut plan.changes),
        ..Report::default()
    }
}

fn finish(
    mode: Mode,
    report: Report,
    mut confirm: impl FnMut(&Report) -> Result<bool>,
    apply: impl FnOnce() -> Result<()>,
) -> Result<Outcome> {
    cancelled()?;
    if mode == Mode::Check {
        return Ok(Outcome::Checked(report));
    }
    if !report.needs_update {
        return Ok(Outcome::Unchanged(report));
    }
    if !confirm(&report)? {
        return Ok(Outcome::Declined(report));
    }
    cancelled()?;
    apply()?;
    Ok(Outcome::Applied(report))
}

fn selected_voices(packages: &[manifest::Package]) -> Vec<String> {
    packages
        .iter()
        .filter(|p| ["en-us", "ja-jp", "ko-kr", "zh-cn"].contains(&p.matching_field.as_str()))
        .map(|p| p.matching_field.clone())
        .collect()
}

/// Optional old layouts only identify candidate offsets. Scan and apply still hash
/// the local bytes, and expired/unavailable official releases do not block updates.
fn installed_layout(
    api: &api::Api,
    root: &Path,
    branch: &manifest::Branch,
    packages: &[manifest::Package],
    version: Option<&str>,
    changed: &HashSet<&str>,
) -> Result<Option<installed::Layout>> {
    let Some(version) = version else {
        return Ok(None);
    };
    match installed::load(root, version, |name| changed.contains(name)) {
        Ok(Some(assets)) => {
            return Ok(Some(installed::Layout {
                assets,
                fetched: None,
            }));
        }
        Ok(None) => (),
        Err(error) => notice!("warning: ignoring installed manifest cache: {error:#}"),
    }
    if version == branch.tag {
        return Ok(None);
    }
    let fetched = (|| -> Result<installed::Layout> {
        let old = api.build_at(branch, version)?;
        let packages: Vec<_> = old
            .manifests
            .into_iter()
            .filter(|old| {
                packages
                    .iter()
                    .any(|new| new.matching_field == old.matching_field)
            })
            .collect();
        let (packages, entries) = api.entries(packages)?;
        Ok(installed::Layout {
            assets: entries.into_iter().map(|entry| entry.asset).collect(),
            fetched: Some(packages),
        })
    })();
    match fetched {
        Ok(layout) => Ok(Some(layout)),
        Err(error) => {
            crate::cancelled()?;
            notice!(
                "warning: installed-release layout unavailable; using target-offset reuse: {error:#}"
            );
            Ok(None)
        }
    }
}

fn load_entries(
    api: &api::Api,
    root: &Path,
    build: api::Build,
    categories: &[manifest::Category],
    args: &Options,
) -> Result<(
    Vec<manifest::Package>,
    Vec<manifest::Entry>,
    Vec<updater::Group>,
)> {
    if args.mode == Mode::Repair {
        let mut scope = updater::repair_scope(root, build.manifests, categories, &args.voice)?;
        let manifests = api.grouped_entries(std::mem::take(&mut scope.packages))?;
        let selection = updater::select_repair(root, &scope, manifests, args.full)?;
        Ok((selection.packages, selection.entries, selection.restored))
    } else {
        let packages =
            updater::select_packages(root, build.manifests, categories, args.full, &args.voice)?;
        let (packages, entries) = api.entries(packages)?;
        Ok((packages, entries, Vec::new()))
    }
}

fn game_directory(directory: Option<PathBuf>) -> Result<PathBuf> {
    match directory {
        Some(path) => Ok(path),
        None => Ok(PathBuf::from(
            std::env::var_os("HOME").context("HOME is not set; pass --game-dir")?,
        )
        .join("Games/Zenless")),
    }
}

/// The folder to work in. For an install it may not exist yet, but it must be unused.
fn target_directory(options: &mut Options) -> Result<PathBuf> {
    let directory = game_directory(options.game_dir.take())?;
    if options.mode != Mode::Install {
        return existing_directory(&directory);
    }
    let root = install::resolve(&directory)?;
    install::ensure_unused(&root)?;
    if options.voice.is_empty() {
        options.voice.push(DEFAULT_VOICE.to_owned());
    }
    Ok(root)
}

fn existing_directory(directory: &Path) -> Result<PathBuf> {
    fs::canonicalize(directory)
        .with_context(|| format!("Opening game directory {}", directory.display()))
}

#[derive(Default)]
struct LocalState {
    version: Option<String>,
    problems: Vec<String>,
    global_evidence: bool,
}

fn local_state(root: &Path, mode: Mode) -> Result<LocalState> {
    if mode == Mode::Install {
        return Ok(LocalState::default());
    }
    let local = inspect_installation(root, mode == Mode::Update)?;
    ensure!(
        mode != Mode::Repair || local.global_evidence,
        "Cannot confirm a Global Windows installation: config.ini and version_info are both missing; restore at least one of them"
    );
    Ok(local)
}

// `strict` keeps the historical update preconditions. Repair inspects the same files
// without failing on damage, because rebuilding that metadata is part of its job.
fn inspect_installation(root: &Path, strict: bool) -> Result<LocalState> {
    ensure!(
        !install::unfinished(root)?,
        "The game in {} is not completely installed; run install again to continue",
        root.display()
    );
    let exe = files::metadata(&files::game_path(root, "ZenlessZoneZero.exe")?)?.is_some();
    ensure!(
        exe || (!strict && looks_like_installation(root)?),
        "Not an existing ZZZ installation: {}; use install to download the game",
        root.display()
    );
    let mut problems = Vec::new();
    if !exe {
        problems.push("ZenlessZoneZero.exe is missing".to_owned());
    }
    let config = read_text(&files::game_path(root, "config.ini")?)?;
    let version_file = read_text(&files::game_path(root, "version_info")?)?;
    let mut version = None;
    let mut global_evidence = false;
    let mut config_global = false;
    if let Some(config) = &config {
        global_evidence = config
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("[General]"));
        match (
            config_value(config, "channel"),
            config_value(config, "sub_channel"),
        ) {
            (Some("1"), Some("0") | None) => config_global = true,
            (Some(_), _) => bail!(
                "Only the official Global channel (1/0) is supported; refusing to mix game distributions"
            ),
            (None, _) if strict => {
                bail!("config.ini has no [General] channel; run repair to rebuild it")
            }
            (None, _) => problems.push("config.ini has no [General] channel".to_owned()),
        }
        match config_value(config, "game_version") {
            Some(value) => version = Some(value.to_owned()),
            None if strict => {
                bail!("config.ini has no [General] game_version; run repair to rebuild it")
            }
            None => problems.push("config.ini has no [General] game_version".to_owned()),
        }
    } else if strict {
        bail!("config.ini is missing; run repair to rebuild it");
    } else {
        problems.push("config.ini is missing".to_owned());
    }
    match version_file.as_deref() {
        Some(text) if text.starts_with("OSPRODWin") => {
            global_evidence = true;
            if version.is_none() {
                let tag = text.trim_start_matches("OSPRODWin").trim();
                if !tag.is_empty() {
                    version = Some(tag.to_owned());
                }
            }
        }
        Some(_) => {
            ensure!(
                config_global,
                "Only Global Windows game files are supported"
            );
            problems.push("version_info is damaged".to_owned());
        }
        None if strict => {}
        None => problems.push("version_info is missing".to_owned()),
    }
    if !strict && files::metadata(&files::game_path(root, "pkg_version")?)?.is_none() {
        problems.push("pkg_version is missing".to_owned());
    }
    Ok(LocalState {
        version,
        problems,
        global_evidence,
    })
}

fn looks_like_installation(root: &Path) -> Result<bool> {
    for name in [
        "version_info",
        "pkg_version",
        "config.ini",
        "file_category_launcher",
    ] {
        if files::metadata(&files::game_path(root, name)?)?.is_some() {
            return Ok(true);
        }
    }
    Ok(files::game_path(root, "ZenlessZoneZero_Data")?.is_dir())
}

fn read_text(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Reading {}", path.display())),
    }
}

fn config_value<'a>(config: &'a str, key: &str) -> Option<&'a str> {
    let mut general = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            general = line.eq_ignore_ascii_case("[General]");
        }
        if general
            && let Some((name, value)) = line.split_once('=')
            && name.trim().eq_ignore_ascii_case(key)
        {
            return Some(value.trim());
        }
    }
    None
}

fn ensure_closed(root: &Path, install: bool) -> Result<()> {
    // Another copy of the game may run during a download. Only an install that was
    // interrupted while putting files in place can have something to run.
    if install && !install::unfinished(root)? {
        return Ok(());
    }
    ensure_game_closed()
}

fn ensure_game_closed() -> Result<()> {
    for process in fs::read_dir("/proc")? {
        let process = process?;
        if !process
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|b| b.is_ascii_digit())
        {
            continue;
        }
        if let Ok(name) = fs::read_to_string(process.path().join("comm")) {
            ensure!(
                !name.to_ascii_lowercase().starts_with("zenlesszonezero"),
                "Close Zenless Zone Zero before changing game files"
            );
        }
    }
    Ok(())
}
