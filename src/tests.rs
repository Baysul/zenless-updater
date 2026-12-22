use super::*;
use std::cell::Cell;

fn report(needs_update: bool) -> Report {
    Report {
        game_dir: PathBuf::from("example"),
        installed_version: None,
        latest_version: "2".into(),
        needs_update,
        metadata_problems: vec![],
        restored_groups: vec![],
        selected_manifests: 0,
        voice_packs: vec![],
        files_checked: 0,
        missing_files: 0,
        changed_files: 0,
        download_bytes: 0,
        staging_bytes: 0,
        selected_install_bytes: 0,
        changes: vec![],
    }
}

fn context() -> RunContext {
    RunContext::new(Cancellation::default(), false)
}

#[test]
fn check_unchanged_and_decline_never_apply() {
    context().enter(|| {
        let no_ask = |_: &Report| -> Result<bool> { panic!("unexpected prompt") };
        let no_apply = || -> Result<()> { panic!("unexpected apply") };
        assert!(matches!(
            finish(Mode::Check, report(true), no_ask, no_apply).unwrap(),
            Outcome::Checked(_)
        ));
        assert!(matches!(
            finish(Mode::Repair, report(false), no_ask, no_apply).unwrap(),
            Outcome::Unchanged(_)
        ));
        assert!(matches!(
            finish(Mode::Update, report(true), |_| Ok(false), no_apply).unwrap(),
            Outcome::Declined(_)
        ));
        assert!(finish(Mode::Update, report(true), |_| bail!("dismissed"), no_apply).is_err());
    });
}

#[test]
fn explicit_approval_applies_once() {
    context().enter(|| {
        let applied = Cell::new(0);
        let result = finish(
            Mode::Update,
            report(true),
            |r| Ok(r.latest_version == "2"),
            || {
                applied.set(applied.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(result, Outcome::Applied(_)));
        assert_eq!(applied.get(), 1);
    });
}

#[test]
fn cancellation_after_prompt_cannot_apply_or_poison_a_new_run() {
    let ctx = context();
    ctx.enter(|| {
        let result = finish(
            Mode::Repair,
            report(true),
            |_| {
                ctx.cancel.cancel();
                Ok(true)
            },
            || panic!("cancelled plan applied"),
        );
        assert!(result.is_err());
        context().enter(|| cancelled().unwrap());
        assert!(cancelled().is_err());
    });
}

#[test]
fn invalid_and_precancelled_runs_stop_before_io() {
    let mut options = Options::new(Mode::Check, None);
    options.jobs = 0;
    assert!(options.validate().is_err());
    options.jobs = 1;
    options.voice = vec!["unknown".into()];
    assert!(options.validate().is_err());
    options.voice.clear();
    let cancel = Cancellation::default();
    cancel.cancel();
    assert!(
        run(
            options,
            cancel,
            |_| panic!("unexpected progress"),
            |_| panic!("unexpected confirmation")
        )
        .is_err()
    );
}

#[test]
fn fresh_state_is_not_created_by_planning_and_lost_lock_races_fail_closed() {
    let temp = std::env::temp_dir().join(format!(
        "zenless-lock-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&temp).unwrap();
    let pending = updater::existing_lock(&temp).unwrap();
    assert!(pending.is_none());
    assert_eq!(fs::read_dir(&temp).unwrap().count(), 0);
    let other = updater::lock_for_apply(&temp, None).unwrap();
    assert!(updater::existing_lock(&temp).is_err());
    drop(other);
    assert!(
        updater::lock_for_apply(&temp, pending).is_err(),
        "never use a plan predating a competing first update"
    );
    let existing = updater::existing_lock(&temp).unwrap();
    assert!(existing.is_some());
    let held = updater::lock_for_apply(&temp, existing).unwrap();
    assert!(updater::existing_lock(&temp).is_err());
    drop(held);
    fs::remove_dir_all(temp).unwrap();
}

#[test]
fn report_keeps_the_cli_json_schema() {
    let value = serde_json::to_value(report(false)).unwrap();
    let fields = [
        "game_dir",
        "installed_version",
        "latest_version",
        "needs_update",
        "metadata_problems",
        "restored_groups",
        "selected_manifests",
        "voice_packs",
        "files_checked",
        "missing_files",
        "changed_files",
        "download_bytes",
        "staging_bytes",
        "selected_install_bytes",
        "changes",
    ];
    assert_eq!(value.as_object().unwrap().len(), fields.len());
    assert!(fields.iter().all(|name| value.get(name).is_some()));
}

#[test]
fn pause_holds_the_commit_boundary_and_cancel_wakes_workers() {
    use std::{sync::mpsc, thread, time::Duration};
    for cancel in [false, true] {
        let control = Cancellation::default();
        assert!(!control.set_paused(true));
        let task = control.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = task.staging(100, || {
                task.completed(65, true, true);
                task.completed(10, true, false);
                task.completed(5, false, true);
                assert!(task.set_paused(true));
                tx.send(None).unwrap();
                if cancel {
                    task.checkpoint()?;
                }
                Ok(())
            });
            tx.send(Some(result.is_ok())).unwrap();
        });
        assert_eq!(rx.recv().unwrap(), None);
        assert_eq!(
            control.download(),
            Some(DownloadProgress {
                downloaded: 70,
                total: 95,
                paused: true
            })
        );
        assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
        if cancel {
            control.cancel();
        } else {
            assert!(control.set_paused(false));
        }
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Some(!cancel)
        );
        worker.join().unwrap();
        assert!(control.download().is_none());
    }
}

#[test]
fn a_failure_reaches_the_caller_while_other_workers_are_paused() {
    use std::{sync::mpsc, thread, time::Duration};
    let control = Cancellation::default();
    let task = control.clone();
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let result = RunContext::new(task.clone(), false).enter(|| {
            task.staging(100, || {
                assert!(task.set_paused(true));
                context::parallel(3, 0..3, |queue| {
                    if queue.next() == Some(0) {
                        thread::sleep(Duration::from_millis(40));
                        bail!("disk full");
                    }
                    task.checkpoint()
                })
            })
        });
        tx.send(result.unwrap_err().to_string()).unwrap();
    });
    // The original error, not one caused by stopping the other workers.
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "disk full"
    );
    worker.join().unwrap();
}
