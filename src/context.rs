//! Per-run cancellation is bound to the caller and its scoped worker threads.
//! No signal handler or process-wide flag is installed.
use anyhow::{Error, Result, ensure};
use std::{
    cell::RefCell,
    panic,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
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
    /// A worker failed, so its paused siblings must stop waiting and return.
    failed: AtomicBool,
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
        // Outside the staging phase nothing can be paused, but a retry may be waiting.
        self.0.wake.notify_all();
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
            .wait_while(self.state(), |p| {
                p.is_some_and(|p| p.paused) && !self.0.failed.load(Ordering::Relaxed)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn checkpoint(&self) -> Result<()> {
        drop(self.ready());
        ensure!(
            !self.0.failed.load(Ordering::Relaxed),
            "Stopped because another worker failed"
        );
        self.check()
    }

    /// Wait before repeating a failed request. Ends early, with an error, once the run is
    /// cancelled or another worker fails.
    pub(crate) fn wait(&self, delay: Duration) -> Result<()> {
        let stopped =
            || self.0.cancelled.load(Ordering::Relaxed) || self.0.failed.load(Ordering::Relaxed);
        drop(
            self.0
                .wake
                .wait_timeout_while(self.state(), delay, |_| !stopped())
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.checkpoint()
    }

    fn worker_failed(&self) {
        self.0.failed.store(true, Ordering::Relaxed);
        // Pair with the waiter's mutex so it cannot miss the notification.
        drop(self.state());
        self.0.wake.notify_all();
    }

    pub(crate) fn staging<T>(&self, total: u64, work: impl FnOnce() -> Result<T>) -> Result<T> {
        self.0.failed.store(false, Ordering::Relaxed);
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
    pub retry_notice: Arc<std::sync::Once>,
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
            retry_notice: Arc::new(std::sync::Once::new()),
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

/// Items handed out to parallel workers one at a time, so none are queued up front.
pub(crate) struct Queue<I> {
    items: Mutex<Option<I>>,
    failure: Mutex<Option<Error>>,
}

impl<I: Iterator> Queue<I> {
    /// The next item, or `None` once every item is taken or a worker has failed.
    pub(crate) fn next(&self) -> Option<I::Item> {
        self.items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()?
            .next()
    }

    /// Keep the first error: later ones may only be its consequences.
    fn fail(&self, error: Error) {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(error);
        *self.items.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Run `work` on up to `threads` threads that share this run's cancellation and `items`.
/// After a failure no further items are handed out, and work in progress finishes.
pub(crate) fn parallel<I>(
    threads: usize,
    items: I,
    work: impl Fn(&Queue<I>) -> Result<()> + Sync,
) -> Result<()>
where
    I: Iterator + Send,
{
    let queue = Queue {
        items: Mutex::new(Some(items)),
        failure: Mutex::new(None),
    };
    let context = RunContext::current();
    let run = || {
        context.enter(|| {
            if let Err(error) = work(&queue) {
                queue.fail(error);
                context.cancel.worker_failed();
            }
        });
    };
    thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..threads.max(1) {
            match thread::Builder::new().spawn_scoped(scope, run) {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    queue.fail(Error::new(error).context("Starting a worker thread"));
                    context.cancel.worker_failed();
                    break;
                }
            }
        }
        for worker in workers {
            if let Err(payload) = worker.join() {
                panic::resume_unwind(payload);
            }
        }
    });
    let failure = queue
        .failure
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    failure.map_or(Ok(()), Err)
}

/// Apply `work` to every item on up to `threads` threads, keeping the order of `items`.
/// Each thread passes its own `state` to every call.
pub(crate) fn parallel_map<T: Sync, S, R: Send>(
    threads: usize,
    items: &[T],
    state: impl Fn() -> S + Sync,
    work: impl Fn(&mut S, &T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let results = Mutex::new(Vec::with_capacity(items.len()));
    parallel(
        threads.min(items.len()),
        items.iter().enumerate(),
        |queue| {
            let mut state = state();
            while let Some((index, item)) = queue.next() {
                cancelled()?;
                let result = work(&mut state, item)?;
                results
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((index, result));
            }
            Ok(())
        },
    )?;
    let mut results = results.into_inner().unwrap_or_else(PoisonError::into_inner);
    results.sort_unstable_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, result)| result).collect())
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
        crate::terminal::message(message);
    }
}
