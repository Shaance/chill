use std::{
    fs,
    io::BufReader,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::Path,
    sync::mpsc,
    thread,
};

use super::*;
use crate::{
    execution::attempt_owner::{ControlReply, Identity},
    host_memory::{CaptureError, ClockStamp, Level, Sample, SwapCounters},
    protocol::{AdmissionPreview, Paging, Pressure, PreviewVerdict, read_frame, send_frame},
};

fn sample(second: u64, out_pages: u64) -> Sample {
    let mono_us = second * 1_000_000;
    Sample {
        level: Some(Level::Normal),
        clock: Ok(ClockStamp::from_micros(mono_us, mono_us)),
        sampled_unix_ms: 0,
        swap: Some(SwapCounters {
            page_bytes: 4096,
            in_pages: 100,
            out_pages,
        }),
    }
}

fn submit(
    scheduler: &mut Scheduler,
    id: &str,
    sample: impl FnOnce() -> Sample,
) -> io::Result<Response> {
    scheduler.submit_with(
        id.to_owned(),
        Invocation {
            cwd: b"/".to_vec(),
            argv: vec![b"/usr/bin/true".to_vec()],
            env: vec![],
        },
        None,
        None,
        None,
        sample,
    )
}

fn queued_preview(scheduler: &Scheduler, id: &str) -> AdmissionPreview {
    let record = scheduler.storage.read(id).unwrap().unwrap();
    assert!(matches!(record.phase, Phase::Queued), "{id} granted early");
    let audit = record.audit.unwrap();
    assert!(audit.slot_occupied);
    assert!(audit.granted_ms.is_none());
    audit.admission_preview.unwrap()
}

fn with_finishing_owner(root: &Path, identity: Identity, exercise: impl FnOnce()) {
    fs::create_dir(root.join(&identity.id)).unwrap();
    let listener = UnixListener::bind(identity.socket(root)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (stop, stopping) = mpsc::channel::<()>();
    thread::scope(|scope| {
        // Dropping the sender before the scope joins also stops the fixture on a panic.
        let _stop = stop;
        scope.spawn(move || {
            while matches!(stopping.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                let (mut stream, _) = match listener.accept() {
                    Ok(peer) => peer,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("fixture owner accept failed: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                let timeout = Some(Duration::from_secs(1));
                stream.set_read_timeout(timeout).unwrap();
                stream.set_write_timeout(timeout).unwrap();
                let (request, control): (Identity, Control) =
                    read_frame(&mut BufReader::new(&mut stream)).unwrap();
                assert_eq!(request, identity);
                assert!(matches!(control, Control::Status));
                send_frame(&mut stream, &(&identity, ControlReply::Finishing)).unwrap();
            }
        });
        exercise();
    });
}

#[test]
fn accepted_preview_keeps_rollback_and_missing_evidence_out_of_grant_authority() {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let store = Storage::lock(root.path()).unwrap();
    let held = "a".repeat(32);
    let identity = Identity {
        id: held.clone(),
        nonce: [7; 16],
    };
    store
        .write(
            &held,
            &Record {
                fingerprint: "held-fixture-grant".into(),
                owner: None,
                phase: Phase::Granted,
                audit: None,
                boot: None,
                release: None,
                release_boot: None,
                nonce: Some(identity.nonce),
                paired_grant: None,
            },
        )
        .unwrap();

    // A reachable nonce-matched owner holds the slot without an operator offer.
    with_finishing_owner(root.path(), identity, || {
        exercise_accepted_previews(root.path(), store, held);
    });
}

fn exercise_accepted_previews(root: &Path, store: Storage, held: String) {
    let mut scheduler = Scheduler::replay(store, None).unwrap();
    scheduler.admission_preview = Sampler::new(Some(0));
    let first = "b".repeat(32);
    assert!(matches!(
        submit(&mut scheduler, &first, || sample(1, 100))
            .unwrap()
            .reply,
        Reply::Job {
            status: Status::Queued,
            ..
        }
    ));
    assert_eq!(
        queued_preview(&scheduler, &first).paging,
        Paging::NoBaseline
    );

    // Install a directory after the key lookup, so the real storage rename
    // fails after the sample. The failed submission cannot seed the sampler.
    let failed = "c".repeat(32);
    let conflict = root.join(format!("{failed}.json"));
    let Err(error) = submit(&mut scheduler, &failed, || {
        fs::create_dir(&conflict).unwrap();
        sample(3, 300)
    }) else {
        panic!("conflicting directory did not refuse the durable acceptance");
    };
    assert!(error.to_string().contains("could not confirm acceptance"));
    fs::remove_dir(&conflict).unwrap();
    assert!(scheduler.storage.read(&failed).unwrap().is_none());

    let next = "d".repeat(32);
    submit(&mut scheduler, &next, || sample(5, 101)).unwrap();
    let preview = queued_preview(&scheduler, &next);
    assert_eq!(
        preview.paging,
        Paging::Observed {
            window_start_mono_us: 1_000_000,
            window_us: 4_000_000,
            swap_in_pages: 0,
            swap_out_pages: 1,
        }
    );
    assert_eq!(preview.verdict, PreviewVerdict::Defer);

    let mut expected_order = vec![first.clone(), next];
    for (digit, second, pages, paging) in [
        ('e', 7, 80, Paging::Rollback),
        ('f', 9, 90, Paging::Rollback),
        ('1', 11, 102, Paging::NoBaseline),
    ] {
        let id = digit.to_string().repeat(32);
        submit(&mut scheduler, &id, || sample(second, pages)).unwrap();
        let preview = queued_preview(&scheduler, &id);
        assert_eq!(preview.paging, paging, "{digit}");
        assert_eq!(preview.verdict, PreviewVerdict::InsufficientEvidence);
        expected_order.push(id);
    }

    let resumed_paging = "5".repeat(32);
    submit(&mut scheduler, &resumed_paging, || Sample {
        level: None,
        ..sample(12, 103)
    })
    .unwrap();
    let preview = queued_preview(&scheduler, &resumed_paging);
    assert_eq!(preview.pressure, Pressure::Unavailable);
    assert_eq!(
        preview.paging,
        Paging::Observed {
            window_start_mono_us: 11_000_000,
            window_us: 1_000_000,
            swap_in_pages: 0,
            swap_out_pages: 1,
        }
    );
    assert_eq!(preview.verdict, PreviewVerdict::Defer);
    expected_order.push(resumed_paging);

    let missing = "2".repeat(32);
    submit(&mut scheduler, &missing, || Sample {
        level: Some(Level::Warning),
        clock: Err(CaptureError::Suspended),
        ..sample(13, 103)
    })
    .unwrap();
    let preview = queued_preview(&scheduler, &missing);
    assert_eq!(preview.pressure, Pressure::Unavailable);
    assert_eq!(preview.paging, Paging::Unavailable);
    assert_eq!(preview.verdict, PreviewVerdict::InsufficientEvidence);
    expected_order.push(missing);

    // Clear quarantine before restarting. A carried quarantined tracker would
    // also return NoBaseline on the first compatible sample after a restart.
    let recovered = "4".repeat(32);
    submit(&mut scheduler, &recovered, || sample(15, 104)).unwrap();
    let preview = queued_preview(&scheduler, &recovered);
    assert_eq!(preview.paging, Paging::NoBaseline);
    assert_eq!(preview.verdict, PreviewVerdict::InsufficientEvidence);
    expected_order.push(recovered);

    let first_record = root.join(format!("{first}.json"));
    let before = fs::read(&first_record).unwrap();
    submit(&mut scheduler, &first, || {
        panic!("key replay sampled again")
    })
    .unwrap();
    assert_eq!(fs::read(first_record).unwrap(), before);
    scheduler.advance().unwrap();
    let Reply::Active(active) = scheduler
        .handle(Request::Active, None, None, None)
        .unwrap()
        .reply
    else {
        panic!("active jobs unavailable");
    };
    let [(current, Status::OwnerPending, _), rest @ ..] = active.as_slice() else {
        panic!("lost the held grant");
    };
    assert_eq!(current, &held);
    assert!(
        rest.iter()
            .all(|(_, status, _)| matches!(status, Status::Queued))
    );
    assert!(rest.iter().map(|(id, _, _)| id).eq(expected_order.iter()));

    drop(scheduler);
    let mut restarted = Scheduler::replay(Storage::lock(root).unwrap(), None).unwrap();
    let fresh = "3".repeat(32);
    // A lower counter distinguishes a new tracker from any retained floor.
    let after_restart = host_memory::continuous_mono_us().unwrap_or(0) + 2_000_000;
    submit(&mut restarted, &fresh, || Sample {
        clock: Ok(ClockStamp::from_micros(after_restart, after_restart)),
        ..sample(17, 1)
    })
    .unwrap();
    let preview = queued_preview(&restarted, &fresh);
    assert_eq!(preview.paging, Paging::NoBaseline);
    assert_eq!(preview.verdict, PreviewVerdict::InsufficientEvidence);
}
