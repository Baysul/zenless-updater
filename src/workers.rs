//! How much runs at once, given the requested jobs, the storage and the process limits.
use crate::md5x16::LANES;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug)]
pub struct Workers {
    /// Threads that hash, decode or access the disk.
    pub jobs: usize,
    /// Files or chunks that each hashing thread reads in turn.
    pub lanes: usize,
    /// Chunk requests in flight. Each waits on the network for most of its life.
    pub transfers: usize,
}

impl Workers {
    pub fn new(root: &Path, jobs: usize) -> Self {
        Self::within(jobs, open_file_limit(), on_hard_disk(root))
    }

    fn within(jobs: usize, open_files: usize, hard_disk: bool) -> Self {
        let jobs = jobs.max(1);
        // The rest is for connections and, in a library, for the application itself.
        let share = open_files / 2;
        Self {
            jobs,
            // Alternating between files would make a hard disk seek for every read, and one
            // stream per job is already faster than such a disk.
            lanes: if hard_disk {
                1
            } else {
                (share / jobs).clamp(1, LANES)
            },
            // A transfer needs a connection and may hold two staged files with originals.
            transfers: (jobs * 2).min(32).min(share / 6).max(1),
        }
    }
}

#[cfg(target_os = "linux")]
fn open_file_limit() -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0 {
        usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)
    } else {
        1024
    }
}

#[cfg(not(target_os = "linux"))]
fn open_file_limit() -> usize {
    256
}

/// Unknown storage, such as a network share, counts as not being a hard disk.
fn on_hard_disk(root: &Path) -> bool {
    let rotational = || {
        let mounts = fs::read_to_string("/proc/self/mountinfo").ok()?;
        // Resolves names such as /dev/mapper/home to the kernel's own, such as dm-0.
        let device = fs::canonicalize(mount_source(&mounts, root)?).ok()?;
        let device = Path::new("/sys/class/block").join(device.file_name()?);
        // Only whole disks have a queue; a partition is a directory inside its disk.
        let device = fs::canonicalize(device).ok()?;
        [device.as_path(), device.parent()?]
            .iter()
            .find_map(|disk| fs::read_to_string(disk.join("queue/rotational")).ok())
    };
    rotational().is_some_and(|value| value.trim() == "1")
}

/// The device of the mount that contains `path`. Comparing device numbers instead would
/// fail on btrfs, where files report a different number than their mount.
fn mount_source(mounts: &str, path: &Path) -> Option<PathBuf> {
    mounts
        .lines()
        .filter_map(|line| {
            let (mount, filesystem) = line.split_once(" - ")?;
            let point = PathBuf::from(unescape(mount.split(' ').nth(4)?));
            let source = filesystem.split(' ').nth(1)?;
            path.starts_with(&point)
                .then(|| (point.components().count(), unescape(source).into()))
        })
        // The last of equally deep mounts is the one on top.
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, source)| source)
}

/// Mount tables write spaces and other separators as a backslash and three octal digits.
fn unescape(field: &str) -> String {
    let mut parts = field.split('\\');
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        if let Some(Ok(byte)) = part.get(..3).map(|code| u8::from_str_radix(code, 8)) {
            plain.push(char::from(byte));
            plain.push_str(&part[3..]);
        } else {
            plain.push('\\');
            plain.push_str(part);
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deepest_and_latest_mount_supplies_the_device() {
        let mounts = "\
45 1 0:38 /@ / rw shared:1 - btrfs /dev/mapper/root rw,subvol=/@
61 45 0:38 /@home /home rw shared:154 - btrfs /dev/mapper/home rw,subvol=/@home
70 61 8:17 / /home/me/My\\040Games rw - ext4 /dev/sdb1 rw
71 61 8:33 / /home/me/My\\040Games rw - ext4 /dev/sdc1 rw
";
        let source = |path: &str| mount_source(mounts, Path::new(path)).unwrap();
        assert_eq!(source("/opt/game"), Path::new("/dev/mapper/root"));
        assert_eq!(source("/home/me/Games"), Path::new("/dev/mapper/home"));
        assert_eq!(source("/home/me/My Games/Zenless"), Path::new("/dev/sdc1"));
        assert_eq!(source("/homework"), Path::new("/dev/mapper/root"));
    }

    #[test]
    fn limits_follow_jobs_storage_and_open_files() {
        let counts = |jobs, files, disk| {
            let workers = Workers::within(jobs, files, disk);
            (workers.lanes, workers.transfers)
        };
        assert_eq!(counts(4, 1024, false), (16, 8));
        assert_eq!(counts(32, 1024, false), (16, 32));
        assert_eq!(counts(4, 1024, true), (1, 8));
        assert_eq!(counts(4, 64, false), (8, 5));
        assert_eq!(counts(32, 8, false), (1, 1));
    }
}
