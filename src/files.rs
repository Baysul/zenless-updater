use crate::{
    cancelled,
    hashing::{Md5, hex},
    manifest::relative_path,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub const STATE: &str = ".zenless-updater";
pub const CHUNK_BUFFER: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    pub fn of(file: &File) -> Result<Self> {
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "Expected a regular file");
        Ok(Self::from(&meta))
    }

    pub fn length(self) -> u64 {
        self.length
    }
}

impl From<&Metadata> for FileIdentity {
    fn from(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

pub fn identity(file: Option<&File>) -> Result<Option<FileIdentity>> {
    file.map(FileIdentity::of).transpose()
}

/// Create an empty file. A leftover is replaced, never truncated: if it is a hard link,
/// truncating it would also empty the file it is linked to.
pub fn create_temporary(path: &Path) -> Result<File> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("Removing {}", path.display()));
        }
        _ => (),
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("Creating {}", path.display()))
}

/// Give a hard-linked stage its own copy of the data, keeping what was already downloaded.
fn detach_stage(path: &Path, stage: &File) -> Result<()> {
    // Copied in steps so that a large file can be interrupted.
    const STEP: u64 = 64 * 1024 * 1024;
    let temporary = path.with_extension("tmp");
    let mut copy = create_temporary(&temporary)?;
    while io::copy(&mut stage.take(STEP), &mut copy)
        .with_context(|| format!("Copying hard-linked stage {}", path.display()))?
        > 0
    {
        cancelled()?;
    }
    fs::rename(&temporary, path)
        .with_context(|| format!("Replacing hard-linked stage {}", path.display()))
}

/// Open the stage at `path` for writing, or create it. A leftover from an interrupted run
/// is returned with the identity it was found with, which planning may have seen.
/// Creation must be exclusive: an existence check cannot distinguish a fresh stage safely.
pub fn open_stage(path: &Path) -> Result<(File, Option<FileIdentity>)> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => Ok((file, None)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let leftover = open_existing(path)?.context("Staging file disappeared")?;
            let found = FileIdentity::of(&leftover)?;
            let meta = leftover.metadata()?;
            if meta.nlink() > 1 {
                detach_stage(path, &leftover)?;
            } else if meta.mode() & 0o200 == 0 {
                // A finished stage has the permissions of the file it replaces, which may
                // be read-only. They are applied again once the stage is complete.
                let mut permissions = meta.permissions();
                permissions.set_mode(permissions.mode() | 0o200);
                leftover.set_permissions(permissions)?;
            }
            let stage = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .with_context(|| format!("Reopening stage {}", path.display()))?;
            Ok((stage, Some(found)))
        }
        Err(error) => Err(error).with_context(|| format!("Opening stage {}", path.display())),
    }
}

/// Seed an exclusively created, empty read/write stage from a readable original.
/// A clone is not checksum proof. An unsupported clone leaves the stage empty;
/// all other errors abort, including a failed reset after a speculative clone.
#[cfg(target_os = "linux")]
pub fn try_reflink(source: &File, stage: &File) -> Result<bool> {
    use std::os::fd::AsRawFd;

    cancelled()?;
    let source_meta = source.metadata()?;
    let stage_meta = stage.metadata()?;
    ensure!(
        source_meta.is_file()
            && stage_meta.is_file()
            && stage_meta.len() == 0
            && stage_meta.nlink() == 1
            && (source_meta.dev() != stage_meta.dev() || source_meta.ino() != stage_meta.ino()),
        "Reflink requires distinct regular files and a new empty stage"
    );
    // SAFETY: both descriptors are live for the call. FICLONE takes the readable
    // source descriptor as an integer, not a pointer; only the writable stage
    // is modified. The platform binding supplies the architecture's ioctl code.
    if unsafe { libc::ioctl(stage.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } >= 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    cancelled()?;
    if !matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EXDEV | libc::EINVAL)
    ) {
        return Err(error).context("Cloning staged file");
    }
    // Even an unsuccessful clone can have changed extents. Never leave its
    // speculative contents behind or allow them to masquerade as resumed data.
    stage
        .set_len(0)
        .context("Resetting unsupported reflink stage")?;
    crate::context::RunContext::current().reflink_notice.call_once(|| {
        notice!(
            "Reflink unavailable ({error}); using verified copies. Further fallback notices are suppressed."
        );
    });
    Ok(false)
}

#[cfg(not(target_os = "linux"))]
pub fn try_reflink(_source: &File, _stage: &File) -> Result<bool> {
    Ok(false)
}

/// Verify a range without allocating a complete decoded chunk or moving a shared cursor.
pub fn matches_chunk(
    file: &File,
    offset: u64,
    size: u64,
    hash: &Md5,
    buffer: &mut [u8],
) -> Result<bool> {
    cancelled()?;
    let end = offset.checked_add(size).context("Chunk offset overflow")?;
    if file.metadata()?.len() < end {
        return Ok(false);
    }
    let mut position = offset;
    let mut digest = md5::Context::new();
    while position < end {
        cancelled()?;
        let count = usize::try_from((end - position).min(buffer.len() as u64))?;
        match file.read_exact_at(&mut buffer[..count], position) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error).context("Reading reusable chunk"),
        }
        digest.consume(&buffer[..count]);
        position += count as u64;
    }
    Ok(digest.finalize().0 == *hash)
}

// Refuse symlinks in every existing component, including the final file.
// The game directory must not be writable by an untrusted concurrent process.
pub fn safe_path(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut path = root.to_owned();
    for component in relative.components() {
        ensure!(
            matches!(component, std::path::Component::Normal(_)),
            "Unsafe relative path"
        );
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(
                !meta.file_type().is_symlink(),
                "Refusing symlink: {}",
                path.display()
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(error).with_context(|| format!("Inspecting {}", path.display()));
            }
        }
    }
    Ok(path)
}

pub fn game_path(root: &Path, name: &str) -> Result<PathBuf> {
    safe_path(root, &relative_path(name)?)
}

pub fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "Expected a regular file: {}",
                path.display()
            );
            Ok(Some(meta))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Inspecting {}", path.display())),
    }
}

pub fn open_existing(path: &Path) -> Result<Option<File>> {
    if metadata(path)?.is_some() {
        Ok(Some(File::open(path)?))
    } else {
        Ok(None)
    }
}

pub fn stage_path(root: &Path, name: &str, hash: &Md5) -> Result<PathBuf> {
    safe_path(
        root,
        &PathBuf::from(STATE).join("staging").join(format!(
            "{:x}-{}",
            md5::compute(name),
            hex(hash)
        )),
    )
}

pub fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?
        .sync_all()
        .with_context(|| format!("Synchronizing {}", path.display()))
}

pub fn sync_parent(path: &Path) -> Result<()> {
    sync_directory(path.parent().context("No parent directory")?)
}

pub fn atomic_write(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let destination = game_path(root, name)?;
    let temporary = safe_path(root, &PathBuf::from(STATE).join("metadata.tmp"))?;
    let mut file = create_temporary(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    game_path(root, name)?;
    fs::rename(&temporary, &destination)?;
    sync_parent(&destination)
}
