//! Per-run cancellation is bound to the caller, its private Rayon workers and
//! the scoped network reader. No signal handler or process-wide flag is installed.
use anyhow::{Result, ensure};
use std::{
    cell::RefCell,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

/// Verified compressed network bytes during staging. The estimate can change
/// when a local chunk becomes available or fails its integrity check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
    pub paused: bool,
}

/// File bytes compared with the official checksums, while scanning an installation
/// or verifying it after an update. Advances as each file finishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanProgress {
    pub checked: u64,
    pub total: u64,
}

#[derive(Default, Debug)]
struct Control {
    cancelled: AtomicBool,
    scan: Mutex<Option<ScanProgress>>,
    transfer: Mutex<Option<DownloadProgress>>,
    wake: Condvar,
}

/// Cooperative, one-shot control for one updater invocation.
#[derive(Clone, Debug, Default)]
pub struct Cancellation(Arc<Control>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
        // Pair with the waiter's mutex so it cannot miss the notification.
        let _ = self.set_paused(false);
    }

    fn state(&self) -> MutexGuard<'_, Option<DownloadProgress>> {
        self.0
            .transfer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Present only while chunks are being staged, never during file replacement.
    #[must_use]
    pub fn download(&self) -> Option<DownloadProgress> {
        *self.state()
    }

    fn scan_state(&self) -> MutexGuard<'_, Option<ScanProgress>> {
        self.0
            .scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Present only while installed files are being hashed.
    #[must_use]
    pub fn scan(&self) -> Option<ScanProgress> {
        *self.scan_state()
    }

    pub(crate) fn scanning<T>(&self, total: u64, work: impl FnOnce() -> T) -> T {
        *self.scan_state() = Some(ScanProgress { checked: 0, total });
        let result = work();
        *self.scan_state() = None;
        result
    }

    pub(crate) fn scanned(&self, size: u64) {
        if let Some(scan) = self.scan_state().as_mut() {
            scan.checked = scan.checked.saturating_add(size);
        }
    }

    /// Stop admitting chunks, or resume. In-flight requests may finish.
    /// Returns false outside the staging phase or after cancellation.
    #[must_use]
    pub fn set_paused(&self, paused: bool) -> bool {
        let mut state = self.state();
        let Some(transfer) = state.as_mut() else {
            return false;
        };
        let active = !self.0.cancelled.load(Ordering::Relaxed);
        transfer.paused = paused && active;
        if !transfer.paused {
            self.0.wake.notify_all();
        }
        active
    }

    fn ready(&self) -> MutexGuard<'_, Option<DownloadProgress>> {
        self.0
            .wake
            .wait_while(self.state(), |p| p.is_some_and(|p| p.paused))
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn checkpoint(&self) -> Result<()> {
        drop(self.ready());
        self.check()
    }

    pub(crate) fn staging<T>(&self, total: u64, work: impl FnOnce() -> Result<T>) -> Result<T> {
        *self.state() = Some(DownloadProgress {
            total,
            ..Default::default()
        });
        let result = work();
        // Atomically leave the pausable phase, including when Pause raced
        // the final chunk. Never commit files while a pause is acknowledged.
        let mut state = if result.is_ok() {
            self.ready()
        } else {
            self.state()
        };
        *state = None;
        self.check()?;
        result
    }

    pub(crate) fn completed(&self, size: u64, planned: bool, fetched: bool) {
        if let Some(p) = self.state().as_mut() {
            if planned {
                p.total = p.total.saturating_sub(size);
            }
            if fetched {
                p.total = p.total.saturating_add(size);
                p.downloaded = p.downloaded.saturating_add(size);
            }
        }
    }

    fn check(&self) -> Result<()> {
        ensure!(
            !self.0.cancelled.load(Ordering::Relaxed),
            "Interrupted; rerun the command to resume staged downloads"
        );
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct RunContext {
    pub cancel: Cancellation,
    terminal: bool,
    #[cfg(target_os = "linux")]
    pub reflink_notice: Arc<std::sync::Once>,
}

thread_local! {
    static ACTIVE: RefCell<Option<RunContext>> = const { RefCell::new(None) };
}

struct Restore(Option<RunContext>);
impl Drop for Restore {
    fn drop(&mut self) {
        ACTIVE.replace(self.0.take());
    }
}

impl RunContext {
    pub(crate) fn new(cancel: Cancellation, terminal: bool) -> Self {
        Self {
            cancel,
            terminal,
            #[cfg(target_os = "linux")]
            reflink_notice: Arc::new(std::sync::Once::new()),
        }
    }

    pub(crate) fn enter<T>(&self, work: impl FnOnce() -> T) -> T {
        let _restore = Restore(ACTIVE.replace(Some(self.clone())));
        work()
    }

    pub(crate) fn current() -> Self {
        ACTIVE.with_borrow(|run| {
            run.as_ref()
                .expect("updater worker without context")
                .clone()
        })
    }
}

pub(crate) fn cancelled() -> Result<()> {
    ACTIVE.with_borrow(|run| {
        run.as_ref()
            .expect("updater worker without context")
            .cancel
            .check()
    })
}

pub(crate) fn terminal_notice(message: std::fmt::Arguments<'_>) {
    if ACTIVE.with_borrow(|run| run.as_ref().is_some_and(|run| run.terminal)) {
        eprintln!("{message}");
    }
}
