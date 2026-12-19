//! Per-run cancellation is bound to the caller, its private Rayon workers and
//! the scoped network reader. No signal handler or process-wide flag is installed.
use anyhow::{Result, ensure};
use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Cooperative, one-shot cancellation for one updater invocation.
#[derive(Clone, Debug, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn check(&self) -> Result<()> {
        ensure!(
            !self.0.load(Ordering::Relaxed),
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
