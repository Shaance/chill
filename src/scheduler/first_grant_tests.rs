use super::*;
use crate::{execution::StreamCapture, host_memory::Level, protocol::Outcome};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

fn replay(root: &Path) -> Scheduler {
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    Scheduler::replay(Storage::lock(root).unwrap(), None).unwrap()
}

fn submit(scheduler: &mut Scheduler, id: &str) -> Reply {
    scheduler
        .submit_with(
            id.to_owned(),
            Invocation {
                cwd: b"/".to_vec(),
                argv: vec![b"/usr/bin/true".to_vec(), id.as_bytes().to_vec()],
                env: vec![],
            },
            None,
            None,
            None,
            || host_memory::Sample {
                level: None,
                clock: Err(host_memory::CaptureError::MissingClock),
                sampled_unix_ms: 0,
                swap: None,
            },
        )
        .unwrap()
        .reply
}

fn record(scheduler: &Scheduler, id: &str) -> Record {
    scheduler.storage.read(id).unwrap().unwrap()
}

fn advance(scheduler: &mut Scheduler, now: Instant, pressure: impl Fn() -> Option<Level>) {
    scheduler
        .advance_with(|| now, || panic!("unexpected CPU/paging read"), pressure)
        .unwrap();
}

fn no_pressure_read() -> Option<Level> {
    panic!("unexpected first-grant pressure read");
}

fn status(scheduler: &mut Scheduler, id: &str) -> Reply {
    scheduler
        .handle(
            Request::Observe {
                id: id.to_owned(),
                output: false,
            },
            None,
            None,
            None,
        )
        .unwrap()
        .reply
}

fn settle(scheduler: &mut Scheduler, id: &str, nonce: [u8; 16]) {
    // The unit-test executable exits without implementing the private owner
    // entry point. Supply the receipt at the real storage/reconciliation seam.
    for owner in &mut scheduler.owners {
        owner.child.wait().unwrap();
    }
    scheduler.owners.clear();
    let identity = attempt_owner::Identity {
        id: id.to_owned(),
        nonce,
    };
    let dir = scheduler.storage.root().join(id);
    fs::create_dir(&dir).unwrap();
    let capture = StreamCapture {
        seen: 0,
        kept: 0,
        state: Capture::Complete,
    };
    let receipt = attempt_owner::AttemptResult::Exited {
        outcome: Outcome::Exit(0),
        captures: [capture; 2],
        started_ms: 1,
        finished_ms: 2,
        cancel_requested: None,
        observed_memory: None,
    };
    fs::write(
        dir.join("receipt"),
        serde_json::to_vec(&(identity, receipt)).unwrap(),
    )
    .unwrap();
    scheduler.refresh_holder(id, Control::Status).unwrap();
    let row = record(scheduler, id);
    assert!(matches!(
        row.phase,
        Phase::Exited {
            outcome: Outcome::Exit(0),
            ..
        }
    ));
    assert_eq!(row.nonce, Some(nonce));
    assert!(scheduler.holders.is_empty());
}

#[test]
fn first_grant_pressure_wakes_on_mailbox_timeout_at_warning() {
    use std::{
        cell::Cell,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
    };

    const PROBE: Duration = Duration::from_secs(3);
    const RECEIVE_WAIT: Duration = Duration::from_millis(20);
    const EARLY_WAKE: &str = "first-grant actor woke before its idle mailbox timeout";
    let root = tempfile::tempdir().unwrap();
    let mut scheduler = replay(root.path());
    let id = "a".repeat(32);
    assert!(matches!(
        submit(&mut scheduler, &id),
        Reply::Job {
            status: Status::Queued,
            ..
        }
    ));
    let accepted = record(&scheduler, &id);
    let warning = AtomicBool::new(false);
    let id = id.as_str();

    let granted = thread::scope(|scope| {
        // Keep the real inbox connected and empty until after the storage read.
        let (mailbox, inbox) = mpsc::channel();
        let (held, observation) = mpsc::channel();
        let (completed, grant_turn) = mpsc::sync_channel(1);
        let warning = &warning;
        let worker = scope.spawn(move || {
            let start = Instant::now();
            let now = Cell::new(start);
            let clock = || now.get();
            let mut retry_at = start;
            let mut held = Some(held);
            let mut waiting_since: Option<Instant> = None;
            let result = scheduler.run_with(inbox, clock, |scheduler| {
                if waiting_since
                    .take()
                    .is_some_and(|since| since.elapsed() < RECEIVE_WAIT)
                {
                    return Err(io::Error::other(EARLY_WAKE));
                }
                let level = if warning.load(Ordering::Acquire) {
                    now.set(retry_at);
                    Level::Warning
                } else {
                    Level::Critical
                };
                scheduler.advance_with(
                    clock,
                    || panic!("unexpected CPU/paging read"),
                    || Some(level),
                )?;
                if let Some(held) = held.take() {
                    if let Some(delay) = scheduler.head_admission.retry_in_at(start) {
                        retry_at = start + delay;
                        // Leave a positive wait on the real receiver. The clock reaches
                        // the deadline only on a later actor turn that sees Warning.
                        now.set(retry_at - RECEIVE_WAIT);
                    }
                    let _ = held.send(status(scheduler, id));
                    waiting_since = Some(Instant::now());
                } else if scheduler.holders.contains_key(id) {
                    // The completed turn has returned from the durable grant write.
                    let _ = completed.try_send(());
                }
                Ok(())
            });
            for owner in &mut scheduler.owners {
                let _ = owner.child.kill();
                owner.child.wait().unwrap();
            }
            result
        });

        let observed = observation
            .recv_timeout(PROBE)
            .expect("Critical turn did not report");
        let queued = crate::storage::read_record(root.path(), id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                observed,
                Reply::Job {
                    status: Status::Queued,
                    critical_pressure_checked_at_ms: Some(_),
                    ..
                }
            ) && matches!(queued.phase, Phase::Queued)
                && queued.nonce.is_none(),
            "the accepted job was not held under Critical"
        );
        warning.store(true, Ordering::Release);
        let turn_completed = grant_turn.recv_timeout(PROBE).is_ok();
        let row = crate::storage::read_record(root.path(), id)
            .unwrap()
            .unwrap();
        let granted = turn_completed
            && matches!(row.phase, Phase::Granted)
            && row.nonce.is_some()
            && row.fingerprint == accepted.fingerprint;
        drop(mailbox);
        let stopped = worker.join().unwrap().unwrap_err();
        assert!(stopped.to_string() != EARLY_WAKE, "{EARLY_WAKE}");
        assert_eq!(stopped.to_string(), "listener stopped");
        granted
    });
    assert!(
        granted,
        "expected durable grant at Warning after an idle mailbox timeout"
    );
}

#[test]
fn first_grant_pressure_resumes_fifo_at_warning() {
    for mode in [None, Some("grant"), Some("observe")] {
        let root = tempfile::tempdir().unwrap();
        if let Some(mode) = mode {
            fs::write(
                root.path().join("admission-policy"),
                serde_json::json!({
                    "volume_floor": [{"path": root.path(), "min_free_bytes": 1}],
                    "overlap": {
                        "mode": mode, "cargo": "/unused/cargo", "max_jobs": 1,
                        "build": {"memory_bytes": 1, "scratch_bytes": 1},
                        "check": {"memory_bytes": 1, "scratch_bytes": 1},
                        "profile": {"server": {
                            "memory_budget_bytes": 3, "margin_bytes": 1,
                            "min_cpu_idle_basis_points": 5000,
                            "max_swap_in_bytes_per_sec": 0, "max_swap_out_bytes_per_sec": 0
                        }}
                    }
                })
                .to_string(),
            )
            .unwrap();
        }
        let mut scheduler = replay(root.path());
        let ids = ["c".repeat(32), "a".repeat(32), "b".repeat(32)];
        let start = Instant::now();
        advance(&mut scheduler, start, no_pressure_read);
        assert!(scheduler.head_admission.retry_in_at(start).is_none());
        for id in &ids {
            assert!(matches!(
                submit(&mut scheduler, id),
                Reply::Job {
                    status: Status::Queued,
                    ..
                }
            ));
        }
        advance(&mut scheduler, start, || Some(Level::Critical));
        assert!(
            ids.iter().all(|id| record(&scheduler, id).nonce.is_none()),
            "premature durable grant under Critical"
        );
        assert!(scheduler.holders.is_empty());
        let Reply::Job {
            status: Status::Queued,
            critical_pressure_checked_at_ms: Some(checked_at),
            admission_wait: None,
            ..
        } = status(&mut scheduler, &ids[0])
        else {
            panic!("the pressure-blocked head must still be queued");
        };
        assert!(matches!(
            status(&mut scheduler, &ids[1]),
            Reply::Job {
                status: Status::Queued,
                critical_pressure_checked_at_ms: None,
                ..
            }
        ));
        let retry = scheduler
            .head_admission
            .retry_in_at(start)
            .expect("actor retry after Critical");
        assert_eq!(retry, Duration::from_secs(30));
        let due = start + retry;
        let before_due = due - Duration::from_nanos(1);
        advance(&mut scheduler, before_due, no_pressure_read);
        assert_eq!(
            scheduler.head_admission.retry_in_at(before_due),
            Some(Duration::from_nanos(1))
        );
        assert!(matches!(status(&mut scheduler, &ids[0]), Reply::Job {
            critical_pressure_checked_at_ms: Some(at), ..
        } if at == checked_at));

        let mut nonces = HashSet::new();
        for (index, id) in ids.iter().enumerate() {
            advance(&mut scheduler, due, || Some(Level::Warning));
            let granted = record(&scheduler, id);
            assert!(
                matches!(granted.phase, Phase::Granted) && granted.nonce.is_some(),
                "expected durable FIFO grant at Warning for {id}"
            );
            let nonce = granted.nonce.unwrap();
            assert!(nonces.insert(nonce));
            assert!(granted.paired_grant.is_none());
            assert_eq!(scheduler.holders.keys().collect::<Vec<_>>(), [id]);
            for tail in &ids[index + 1..] {
                let row = record(&scheduler, tail);
                assert!(matches!(row.phase, Phase::Queued) && row.nonce.is_none());
            }
            // Do not contact the synthetic owner while testing both fences.
            scheduler.holders.get_mut(id).unwrap().next_probe = None;
            advance(&mut scheduler, due, no_pressure_read);
            scheduler.holders.get_mut(id).unwrap().offer = Some("offer".into());
            advance(&mut scheduler, due, no_pressure_read);
            assert_eq!(scheduler.holders.keys().collect::<Vec<_>>(), [id]);
            assert_eq!(record(&scheduler, id).nonce, Some(nonce));
            settle(&mut scheduler, id, nonce);
            assert!(matches!(
                submit(&mut scheduler, id),
                Reply::Job {
                    status: Status::Exited { .. },
                    ..
                }
            ));
            assert_eq!(record(&scheduler, id).nonce, Some(nonce));
        }
        advance(&mut scheduler, due, no_pressure_read);
        assert!(scheduler.head_admission.retry_in_at(due).is_none());
    }
}

#[test]
fn first_grant_pressure_respects_disk_and_cancel_fences() {
    let root = tempfile::tempdir().unwrap();
    let volume = root.path().join("volume");
    fs::write(
        root.path().join("admission-policy"),
        serde_json::json!({
            "volume_floor": [{"path": volume, "min_free_bytes": 1}]
        })
        .to_string(),
    )
    .unwrap();
    let mut scheduler = replay(root.path());
    let [disk, critical, next] = ["a".repeat(32), "b".repeat(32), "c".repeat(32)];
    for id in [&disk, &critical, &next] {
        submit(&mut scheduler, id);
    }
    let now = Instant::now() + Duration::from_secs(3600);
    advance(&mut scheduler, now, no_pressure_read);
    assert!(matches!(
        status(&mut scheduler, &disk),
        Reply::Job {
            status: Status::Queued,
            admission_wait: Some(_),
            critical_pressure_checked_at_ms: None,
            ..
        }
    ));
    fs::create_dir(volume).unwrap();
    let retry = scheduler.head_admission.retry_in_at(now).unwrap();
    assert_eq!(retry, Duration::from_secs(30));
    let now = now + retry - Duration::from_nanos(1);
    advance(&mut scheduler, now, no_pressure_read);
    for (id, level) in [(disk, None), (critical, Some(Level::Critical))] {
        if level.is_some() {
            advance(&mut scheduler, now, || level);
            assert!(matches!(
                status(&mut scheduler, &id),
                Reply::Job {
                    status: Status::Queued,
                    admission_wait: None,
                    critical_pressure_checked_at_ms: Some(_),
                    ..
                }
            ));
        }
        let cancel = scheduler
            .handle(Request::Cancel { id: id.clone() }, None, None, None)
            .unwrap();
        assert!(matches!(
            cancel.reply,
            Reply::Job {
                status: Status::Cancelled,
                admission_wait: None,
                critical_pressure_checked_at_ms: None,
                ..
            }
        ));
        assert!(record(&scheduler, &id).nonce.is_none());
        assert!(scheduler.head_admission.retry_in_at(now).is_none());
    }
    advance(&mut scheduler, now, || None);
    let nonce = record(&scheduler, &next)
        .nonce
        .expect("Unknown must permit the new head");
    settle(&mut scheduler, &next, nonce);
}

#[cfg(target_os = "linux")]
#[test]
fn first_grant_pressure_portable_linux_dispatches() {
    let root = tempfile::tempdir().unwrap();
    let mut scheduler = replay(root.path());
    let id = "a".repeat(32);
    submit(&mut scheduler, &id);
    scheduler.advance().unwrap();
    let nonce = record(&scheduler, &id)
        .nonce
        .expect("portable Linux path must grant");
    settle(&mut scheduler, &id, nonce);
}
