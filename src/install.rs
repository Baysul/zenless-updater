//! Rules for downloading the game into a new folder.
//!
//! Only an unused folder is accepted, so an install never mixes with other files. While it
//! downloads, everything stays in the updater's state directory. A marker is created there
//! just before the first game file is put in place, so that an install interrupted from
//! then on can continue. `config.ini` is written last and ends the install.
use crate::{
    InstallTarget,
    files::{
        self, STATE, atomic_write, create_temporary, game_path, safe_path, stage_path, sync_parent,
    },
    updater::{Plan, available_space, ensure_space},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashSet,
    ffi::OsString,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

/// Read by the official launcher and the game to tell a base install from a full one.
const PACKAGE_TYPE: &str = "ZenlessZoneZero_Data/Persistent/KBasePackage";

fn marker(root: &Path) -> Result<PathBuf> {
    safe_path(root, &PathBuf::from(STATE).join("publishing"))
}

/// Resolve links in the part of `directory` that exists. The rest is created only after
/// the plan is confirmed.
pub fn resolve(directory: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(directory)?;
    let mut missing: Vec<OsString> = Vec::new();
    for existing in absolute.ancestors() {
        match fs::canonicalize(existing) {
            Ok(mut root) => {
                root.extend(missing.iter().rev());
                return Ok(root);
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(existing).is_err() =>
            {
                let Some(Component::Normal(name)) = existing.components().next_back() else {
                    bail!("Unsupported game directory {}", directory.display());
                };
                missing.push(name.to_owned());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Opening game directory {}", directory.display()));
            }
        }
    }
    bail!("Unsupported game directory {}", directory.display())
}

/// Whether an install into `root` was interrupted while putting its files in place.
pub fn unfinished(root: &Path) -> Result<bool> {
    Ok(files::metadata(&marker(root)?)?.is_some()
        && files::metadata(&game_path(root, "config.ini")?)?.is_none())
}

/// What installing into `root` would start from.
pub fn target(root: &Path) -> Result<InstallTarget> {
    ensure_unused(root)?;
    // Created once a plan is confirmed, and the only thing an accepted folder can hold
    // before files are put in place.
    Ok(if root.join(STATE).is_dir() {
        InstallTarget::Unfinished
    } else {
        InstallTarget::New
    })
}

/// Create the approved folder, unless something has taken its place since planning.
pub fn prepare(root: &Path) -> Result<()> {
    ensure_unused(root)?;
    fs::create_dir_all(root).with_context(|| format!("Creating {}", root.display()))?;
    ensure_unused(root)
}

/// Refuse every folder that holds something other than an interrupted install.
pub fn ensure_unused(root: &Path) -> Result<()> {
    match fs::canonicalize(root) {
        // `root` had no links in it when it was resolved.
        Ok(current) => ensure!(
            current == root,
            "{} now leads to {}; rerun the command",
            root.display(),
            current.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => {
            return Err(error).with_context(|| format!("Opening {}", root.display()));
        }
    }
    if unfinished(root)? {
        return Ok(());
    }
    let items = match fs::read_dir(root) {
        Ok(items) => items,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("Reading {}", root.display()));
        }
    };
    for item in items {
        let name = item?.file_name();
        if name != STATE {
            ensure!(
                !crate::looks_like_installation(root)?,
                "{} already contains the game; use update or repair instead",
                root.display()
            );
            bail!(
                "{} contains other files, such as {}; choose a new or empty folder for the game",
                root.display(),
                name.display()
            );
        }
    }
    Ok(())
}

/// Called when everything is downloaded and verified, before the first file is put in place.
pub fn begin(root: &Path) -> Result<()> {
    let marker = marker(root)?;
    // Left alone when resuming: without it, a crash right now would block every retry.
    if files::metadata(&marker)?.is_none() {
        create_temporary(&marker)?.sync_all()?;
        sync_parent(&marker)?;
    }
    Ok(())
}

/// Called once `config.ini` is in place. A leftover marker would be ignored from then on.
pub fn clean_up(root: &Path, plan: &Plan) -> Result<()> {
    match fs::remove_file(marker(root)?) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(error).context("Removing the install marker");
        }
        _ => (),
    }
    remove_unused(root, plan)
}

/// Downloads that `plan` has no use for, left by an attempt at another release or with
/// other options, and the space they take. Files with unexpected names are left alone.
fn unused_downloads(root: &Path, plan: &Plan) -> Result<(Vec<PathBuf>, u64)> {
    let mut used = HashSet::new();
    for file in &plan.changed {
        let asset = &plan.entries[file.entry].asset;
        used.insert(stage_path(root, &asset.name, &asset.hash)?);
    }
    let items = match fs::read_dir(safe_path(root, &PathBuf::from(STATE).join("staging"))?) {
        Ok(items) => items,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(error).context("Reading the staging directory"),
    };
    let (mut unused, mut bytes) = (Vec::new(), 0);
    for item in items {
        let item = item?;
        let meta = item.metadata()?;
        let is_stage = item.file_name().to_str().is_some_and(|name| {
            let name = name.strip_suffix(".tmp").unwrap_or(name);
            name.len() == 65
                && name.bytes().enumerate().all(|(index, byte)| {
                    byte.is_ascii_hexdigit() && index != 32 || byte == b'-' && index == 32
                })
        });
        if is_stage && meta.is_file() && !used.contains(&item.path()) {
            unused.push(item.path());
            // Deleting one of several links to the same data frees nothing.
            if meta.nlink() == 1 {
                bytes += meta.blocks() * 512;
            }
        }
    }
    Ok((unused, bytes))
}

/// Check the free space before asking for confirmation, counting what can be deleted.
pub fn ensure_room(root: &Path, plan: &Plan) -> Result<()> {
    let reclaimable = unused_downloads(root, plan)?.1;
    ensure_space(plan, available_space(root)?.saturating_add(reclaimable))
}

/// Delete unused downloads, but only when the space is needed: the user may have left out
/// an option by mistake, and running the right command would then want them back.
pub fn make_room(root: &Path, plan: &Plan) -> Result<()> {
    let available = available_space(root)?;
    if ensure_space(plan, available).is_err() {
        remove_unused(root, plan)?;
    }
    Ok(())
}

fn remove_unused(root: &Path, plan: &Plan) -> Result<()> {
    let (unused, bytes) = unused_downloads(root, plan)?;
    for path in &unused {
        fs::remove_file(path).with_context(|| format!("Removing {}", path.display()))?;
    }
    if !unused.is_empty() {
        notice!(
            "Deleted {} MiB from an earlier attempt that this install does not use.",
            bytes / (1024 * 1024)
        );
    }
    Ok(())
}

/// Record which kind of install this is, as the official launcher does.
pub fn record_package_type(root: &Path, full: bool) -> Result<()> {
    let path = game_path(root, PACKAGE_TYPE)?;
    fs::create_dir_all(path.parent().context("No package type directory")?)?;
    let kind = if full { "FULL" } else { "BASE" };
    atomic_write(
        root,
        PACKAGE_TYPE,
        format!(r#"{{"packageType":"{kind}"}}"#).as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("zenless-install-{}-{name}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(fs::canonicalize(path).unwrap())
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn refusal(root: &Path) -> String {
        ensure_unused(root).unwrap_err().to_string()
    }

    #[test]
    fn a_missing_folder_is_resolved_through_links_but_not_created() {
        let folder = Folder::new("resolve");
        let real = folder.0.join("real");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, folder.0.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", folder.0.join("broken")).unwrap();
        let root = resolve(&folder.0.join("link/new/Game")).unwrap();
        assert_eq!(root, real.join("new/Game"));
        ensure_unused(&root).unwrap();
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
        assert!(resolve(&folder.0.join("broken/Game")).is_err());
        assert!(resolve(&folder.0.join("missing/../Game")).is_err());
    }

    #[test]
    fn only_unused_folders_and_unfinished_installs_are_accepted() {
        let folder = Folder::new("accept");
        let root = &folder.0;
        assert_eq!(target(root).unwrap(), InstallTarget::New);
        // All that an install leaves behind while it is still downloading.
        fs::create_dir_all(root.join(STATE).join("staging")).unwrap();
        assert_eq!(target(root).unwrap(), InstallTarget::Unfinished);
        fs::write(root.join("notes.txt"), "mine").unwrap();
        assert!(refusal(root).contains("such as notes.txt"));
        fs::write(root.join("version_info"), "OSPRODWin1.0.0").unwrap();
        assert!(refusal(root).contains("already contains the game"));
        // Interrupted while files were being moved into place.
        begin(root).unwrap();
        assert!(unfinished(root).unwrap());
        assert_eq!(target(root).unwrap(), InstallTarget::Unfinished);
        // Interrupted after the last step but before the marker was removed.
        fs::write(root.join("config.ini"), "[General]").unwrap();
        assert!(!unfinished(root).unwrap());
        assert!(refusal(root).contains("already contains the game"));
    }

    #[test]
    fn the_marker_never_empties_a_file_it_is_linked_to() {
        let folder = Folder::new("marker");
        fs::create_dir_all(folder.0.join(STATE)).unwrap();
        let other = folder.0.join("other");
        fs::write(&other, "mine").unwrap();
        fs::hard_link(&other, marker(&folder.0).unwrap()).unwrap();
        begin(&folder.0).unwrap();
        assert_eq!(fs::read(&other).unwrap(), b"mine");
        assert!(unfinished(&folder.0).unwrap());
    }

    #[test]
    fn a_folder_replaced_by_a_link_after_planning_is_refused() {
        let folder = Folder::new("replaced");
        let elsewhere = folder.0.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let root = resolve(&folder.0.join("Game")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        assert!(prepare(&root).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_file_is_not_a_game_folder() {
        let folder = Folder::new("file");
        let file = folder.0.join("file");
        fs::write(&file, "").unwrap();
        assert!(ensure_unused(&file).is_err());
    }
}
