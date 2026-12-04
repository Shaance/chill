use super::*;
use crate::host_memory::{ClockStamp, CpuTicks, Level, Resources, Sample, SwapCounters};
use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt, fs::symlink},
};

const TEST_BUDGET_INTERACTIVE: u64 = 200;
const TEST_BUDGET_SERVER: u64 = 250;

fn observed(second: u64, level: Level, out_pages: u64) -> Sample {
    let us = second * 1_000_000;
    Sample {
        level: Some(level),
        clock: Ok(ClockStamp::from_micros(us, us)),
        sampled_unix_ms: 0,
        swap: Some(SwapCounters {
            page_bytes: 4096,
            in_pages: 1,
            out_pages,
        }),
    }
}

fn must_not_read_first_pressure() -> Option<Level> {
    panic!("a first-slot pressure read requires an eligible empty slot");
}

fn keyed_status(scheduler: &mut Scheduler, id: &str) -> Reply {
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

#[test]
fn holder_refresh_becomes_due_at_the_probe_deadline() {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let storage = Storage::lock(root.path()).unwrap();
    let mut scheduler = Scheduler::replay(storage, None).unwrap();
    let id = "a".repeat(32);
    // A visible release clears the probe without contacting an owner.
    scheduler
        .storage
        .write(
            &id,
            &Record {
                fingerprint: "due-refresh-fixture".into(),
                owner: None,
                phase: Phase::Granted,
                audit: None,
                boot: None,
                release: Some(Release {
                    origin: ReleaseOrigin::Operator {
                        offer: "b".repeat(32),
                        peer_uid: 0,
                    },
                    released_ms: 1,
                }),
                release_boot: None,
                nonce: Some([1; 16]),
                paired_grant: None,
            },
        )
        .unwrap();
    let t0 = Instant::now() + Duration::from_secs(3600);
    let before_due = t0 - Duration::from_nanos(1);
    let mut holder = Holder::new();
    holder.next_probe = Some(t0);
    scheduler.holders.insert(id.clone(), holder);

    let must_not_sample = || panic!("no queued work to sample for");
    scheduler
        .advance_with(|| before_due, must_not_sample, must_not_read_first_pressure)
        .unwrap();
    assert_eq!(scheduler.holders[&id].next_probe, Some(t0));

    // Only the later due check sees the deadline.
    let clock = std::cell::Cell::new(before_due);
    scheduler
        .advance_with(
            || clock.replace(t0),
            must_not_sample,
            must_not_read_first_pressure,
        )
        .unwrap();
    assert_eq!(scheduler.holders[&id].next_probe, None);
}

#[test]
fn keyed_observe_reports_the_operands_used_at_the_checked_sample() {
    use serde_json::json;

    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let storage = Storage::lock(root.path()).unwrap();
    let mut scheduler = Scheduler::replay(storage, None).unwrap();
    scheduler.overlap = Some(Overlap::new(
        serde_json::from_value(json!({
            "mode": "observe",
            "cargo": "/unused/cargo",
            "max_jobs": 1,
            "build": {"memory_bytes":1, "scratch_bytes":1},
            "check": {"memory_bytes":1, "scratch_bytes":1},
            "profile": {"server": {
                "memory_budget_bytes": 3, "margin_bytes": 1,
                "min_cpu_idle_basis_points": 4100,
                "max_swap_in_bytes_per_sec": 20480,
                "max_swap_out_bytes_per_sec": 45056
            }}
        }))
        .unwrap(),
    ));

    let incumbent = "a".repeat(32);
    let contender = "b".repeat(32);
    let next = "c".repeat(32);
    let replacement = "d".repeat(32);
    let classified = Classified {
        executable: "/unused/cargo".into(),
        estimate: serde_json::from_value(json!({"memory_bytes":1, "scratch_bytes":1})).unwrap(),
    };
    let mut holder = Holder::new();
    // Seed the scheduler's incumbent view without starting or probing a process.
    holder.state = HolderState::Reported(Status::Running { pid: 1 });
    holder.next_probe = None;
    holder.estimate = Some(classified.estimate);
    scheduler.holders.insert(incumbent.clone(), holder);
    for id in [&contender, &next] {
        scheduler
            .submit_with(
                id.clone(),
                Invocation {
                    cwd: b"/".to_vec(),
                    argv: vec![b"cargo".to_vec(), b"build".to_vec(), b"-j1".to_vec()],
                    env: vec![],
                },
                None,
                None,
                Some(classified.clone()),
                || panic!("Observe compares host readings only at the second-slot decision"),
            )
            .unwrap();
    }

    let stored = root.path().join(format!("{contender}.json"));
    let original = fs::read(&stored).unwrap();
    let start = Instant::now();
    // The second sample meets both paging limits and the CPU reserve exactly.
    let readings = [
        (1011, [101, 203], [1001, 2003, 3007, 4009]),
        (1019, [106, 214], [1042, 2016, 3024, 4038]),
    ];
    for ((stamp, [swap_in, swap_out], ticks), second) in readings.into_iter().zip(1..) {
        let counters = [swap_in, swap_out].into_iter().chain(ticks.map(u64::from));
        assert_eq!(counters.collect::<std::collections::BTreeSet<_>>().len(), 6);
        let mut sample = observed(second, Level::Normal, swap_out);
        sample.sampled_unix_ms = stamp;
        sample.swap.as_mut().unwrap().in_pages = swap_in;
        scheduler
            .advance_with(
                || start + Duration::from_secs(second),
                || Resources {
                    memory: sample,
                    cpu: Some(CpuTicks(ticks)),
                },
                must_not_read_first_pressure,
            )
            .unwrap();
    }

    let reply = keyed_status(&mut scheduler, &contender);
    assert!(matches!(
        &reply,
        Reply::Job {
            status: Status::Queued,
            ..
        }
    ));
    assert_eq!(scheduler.holders.len(), 1);
    assert_eq!(fs::read(&stored).unwrap(), original);

    let mut frame = Vec::new();
    crate::protocol::send_frame(&mut frame, &reply).unwrap();
    let wire: serde_json::Value = crate::protocol::read_frame(&mut frame.as_slice()).unwrap();
    let advice = &wire["Job"]["audit"]["second_slot_advice"];
    assert_eq!(advice["checked_at_ms"], 1019);
    assert_eq!(advice["pressure"], "normal");
    assert_eq!(advice["check"], json!({"decision":"eligible"}));

    let paging = &advice["inputs"]["paging"];
    let unsigned = |key: &str| paging[key].as_u64().unwrap();
    assert_eq!(
        unsigned("swap_out_pages"),
        11,
        "keyed swap-out operand at 1019"
    );
    assert_eq!(
        paging,
        &json!({
            "swap_in_pages": 5, "swap_out_pages": 11,
            "page_bytes": 4096, "interval_us": 1_000_000,
            "max_swap_in_bytes_per_sec": 20_480, "max_swap_out_bytes_per_sec": 45_056
        })
    );
    let rate = |key| unsigned(key) * unsigned("page_bytes") * 1_000_000 / unsigned("interval_us");
    assert_eq!(
        (rate("swap_in_pages"), rate("swap_out_pages")),
        (20_480, 45_056)
    );

    let cpu = &advice["inputs"]["cpu"];
    assert_eq!(
        cpu,
        &json!({"idle_ticks":41, "total_ticks":100, "min_idle_basis_points":4100})
    );
    let idle_basis_points =
        cpu["idle_ticks"].as_u64().unwrap() * 10_000 / cpu["total_ticks"].as_u64().unwrap();
    assert_eq!(idle_basis_points, 4100);

    let queued_advice = |scheduler: &mut Scheduler, id: &str| {
        let Reply::Job {
            status: Status::Queued,
            audit: Some(audit),
            overlap_wait: None,
            ..
        } = keyed_status(scheduler, id)
        else {
            panic!("expected queued Observe status with audit");
        };
        audit.second_slot_advice
    };
    let last = queued_advice(&mut scheduler, &contender).unwrap();
    assert!(queued_advice(&mut scheduler, &next).is_none());
    let must_not_sample = || panic!("no host sample is due");
    let cooldown = start + Duration::from_secs(2);
    scheduler
        .advance_with(|| cooldown, must_not_sample, must_not_read_first_pressure)
        .unwrap();
    assert_eq!(queued_advice(&mut scheduler, &contender), Some(last));

    // An offer fences even a holder whose reported status is still Running.
    scheduler.holders.get_mut(&incumbent).unwrap().offer = Some("offer".into());
    assert!(queued_advice(&mut scheduler, &contender).is_none());
    scheduler
        .advance_with(|| cooldown, must_not_sample, must_not_read_first_pressure)
        .unwrap();
    let mut holder = scheduler.holders.remove(&incumbent).unwrap();
    holder.offer = None;
    holder.estimate = None;
    scheduler.holders.insert(replacement.clone(), holder);
    // Read before advance can compare this head with the replacement holder.
    assert!(queued_advice(&mut scheduler, &contender).is_none());
    // Recent reads held rows. Supply the synthetic holder's row without probing its PID.
    let mut held = scheduler.storage.read(&contender).unwrap().unwrap();
    held.phase = Phase::Granted;
    held.nonce = Some([1; 16]);
    let audit = held.audit.as_mut().unwrap();
    audit.granted_ms = Some(audit.submitted_ms);
    scheduler.storage.write(&replacement, &held).unwrap();
    let recent = scheduler.handle(Request::Recent, None, None, None).unwrap();
    frame.clear();
    crate::protocol::send_frame(&mut frame, &recent.reply).unwrap();
    let recent_wire: serde_json::Value =
        crate::protocol::read_frame(&mut frame.as_slice()).unwrap();
    let job = recent_wire["Recent"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"].as_str() == Some(contender.as_str()))
        .unwrap();
    assert_eq!(&job["audit"]["second_slot_advice"], advice);

    let cancelled = scheduler.cancel(contender.clone()).unwrap().reply;
    assert!(matches!(
        cancelled,
        Reply::Job {
            status: Status::Cancelled,
            ..
        }
    ));
    let cancelled = scheduler.storage.read(&contender).unwrap().unwrap();
    assert!(matches!(cancelled.phase, Phase::Cancelled));
    assert_eq!(cancelled.audit.unwrap().second_slot_advice, Some(last));
    assert!(queued_advice(&mut scheduler, &next).is_none());
    let head = scheduler.waiting.front().unwrap();
    assert_eq!(head.id, next);
    assert!(head.record.audit.unwrap().second_slot_advice.is_none());

    // A separate head survives a holder change and is evaluated again.
    scheduler
        .advance_with(|| cooldown, must_not_sample, must_not_read_first_pressure)
        .unwrap();
    scheduler
        .waiting
        .front_mut()
        .unwrap()
        .record
        .audit
        .as_mut()
        .unwrap()
        .second_slot_advice
        .as_mut()
        .unwrap()
        .checked_at_ms = 7;
    let prior = queued_advice(&mut scheduler, &next).unwrap();
    assert_eq!(
        prior.check,
        SecondSlotCheck::Deferred {
            reason: OverlapWaitReason::IncumbentEstimateUnavailable,
        }
    );
    scheduler
        .advance_with(|| cooldown, must_not_sample, must_not_read_first_pressure)
        .unwrap();
    assert_eq!(queued_advice(&mut scheduler, &next), Some(prior));

    let holder = scheduler.holders.remove(&replacement).unwrap();
    scheduler.holders.insert(incumbent, holder);
    scheduler
        .advance_with(|| cooldown, must_not_sample, must_not_read_first_pressure)
        .unwrap();
    let fresh = queued_advice(&mut scheduler, &next).unwrap();
    assert_eq!(fresh.check, prior.check);
    assert_ne!(fresh.checked_at_ms, prior.checked_at_ms);
}

#[test]
fn fresh_fitting_evidence_grants_the_fifo_head_beside_the_remaining_owner() {
    for (profile, budget) in [
        ("interactive", TEST_BUDGET_INTERACTIVE),
        ("server", TEST_BUDGET_SERVER),
    ] {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let alias = root.path().join("cargo");
        // The fixture's explicitly trusted stand-in exercises canonical proxy
        // matching. Neither a Cargo compile nor actual host sampling is involved.
        symlink("/bin/sh", &alias).unwrap();
        let mut policy = serde_json::json!({
            "volume_floor": [{"path": root.path(), "min_free_bytes": 1}],
            "overlap": {
                "cargo": alias, "max_jobs": 2,
                "build": {"memory_bytes":100, "scratch_bytes":1},
                "check": {"memory_bytes":100, "scratch_bytes":1}
            }
        });
        policy["overlap"]["profile"][profile] = serde_json::json!({
            "memory_budget_bytes": budget, "margin_bytes":50,
            "min_cpu_idle_basis_points":5000,
            "max_swap_in_bytes_per_sec":0, "max_swap_out_bytes_per_sec":0
        });
        fs::write(root.path().join("admission-policy"), policy.to_string()).unwrap();

        let storage = Storage::lock(root.path()).unwrap();
        let mut scheduler = Scheduler::replay(storage, None).unwrap();
        let classifier = scheduler.classifier().unwrap();
        let (previous, held, blocked, head, tail) = (
            "a".repeat(32),
            "b".repeat(32),
            "e".repeat(32),
            "c".repeat(32),
            "d".repeat(32),
        );
        let invocation = |argv: &[&[u8]]| Invocation {
            cwd: root.path().as_os_str().as_bytes().to_vec(),
            argv: argv.iter().map(|arg| arg.to_vec()).collect(),
            env: vec![(
                b"PATH".to_vec(),
                root.path().as_os_str().as_bytes().to_vec(),
            )],
        };
        let build = || invocation(&[b"cargo", b"build", b"-j", b"1", b"--offline"]);
        let read = || observed(1, Level::Normal, 100);
        for id in [&previous, &held, &blocked, &head, &tail] {
            scheduler
                .submit_with(
                    id.clone(),
                    build(),
                    None,
                    None,
                    (id != &blocked).then(|| classifier.classify(&build()).unwrap()),
                    read,
                )
                .unwrap();
        }

        // Seed an already settled first slot and its still-running exact peer.
        // Keep the current actor's real classified reservation on that peer.
        let previous_job = scheduler.waiting.pop_front().unwrap();
        let held_job = scheduler.waiting.pop_front().unwrap();
        assert_eq!((&previous_job.id, &held_job.id), (&previous, &held));
        let mut previous_record = previous_job.record;
        previous_record.phase = Phase::Exited {
            outcome: crate::protocol::Outcome::Exit(0),
            truncated: false,
            incomplete: false,
            cancel_requested: None,
        };
        previous_record.nonce = Some([1; 16]);
        scheduler
            .storage
            .write(&previous, &previous_record)
            .unwrap();
        let mut held_record = held_job.record;
        held_record.phase = Phase::Granted;
        held_record.nonce = Some([2; 16]);
        held_record.paired_grant = Some(PairedGrant {
            slot: GrantSlot::Second,
            peer_id: previous.clone(),
            peer_nonce: [1; 16],
        });
        scheduler.storage.write(&held, &held_record).unwrap();
        let estimate = classifier.classify(&build()).unwrap().estimate;
        let mut holder = Holder::new();
        holder.state = HolderState::Reported(Status::Running { pid: 1 });
        holder.next_probe = None;
        holder.estimate = Some(estimate);
        scheduler.holders.insert(held.clone(), holder);
        let held_path = root.path().join(format!("{held}.json"));
        let original_held = fs::read(&held_path).unwrap();

        let start = Instant::now();
        let must_not_sample = || panic!("an unclassified pair has no pressure evidence to read");
        let wait = |scheduler: &mut Scheduler, id: &str| {
            let Reply::Job { overlap_wait, .. } = keyed_status(scheduler, id) else {
                panic!("queued head must have a job status");
            };
            overlap_wait
        };
        use OverlapWaitReason::*;
        scheduler.holders.get_mut(&held).unwrap().estimate = None;
        scheduler
            .advance_with(|| start, must_not_sample, must_not_read_first_pressure)
            .unwrap();
        assert_eq!(
            wait(&mut scheduler, &blocked).unwrap().reason,
            IncumbentEstimateUnavailable
        );
        scheduler.holders.get_mut(&held).unwrap().estimate = Some(estimate);
        scheduler
            .advance_with(|| start, must_not_sample, must_not_read_first_pressure)
            .unwrap();
        assert_eq!(
            wait(&mut scheduler, &blocked).unwrap().reason,
            CandidateUnclassified
        );

        // A repeated pure denial does not pretend to be a new observation.
        scheduler.overlap_wait.as_mut().unwrap().2.checked_at_ms = 7;
        let blocked_record = root.path().join(format!("{blocked}.json"));
        let original_blocked = fs::read(&blocked_record).unwrap();
        scheduler
            .advance_with(|| start, must_not_sample, must_not_read_first_pressure)
            .unwrap();
        assert_eq!(wait(&mut scheduler, &blocked).unwrap().checked_at_ms, 7);
        assert_eq!(fs::read(&blocked_record).unwrap(), original_blocked);
        assert!(wait(&mut scheduler, &head).is_none());

        let holder = scheduler.holders.remove(&held).unwrap();
        scheduler.holders.insert(previous.clone(), holder);
        assert!(wait(&mut scheduler, &blocked).is_none());
        scheduler
            .advance_with(|| start, must_not_sample, must_not_read_first_pressure)
            .unwrap();
        let fresh = wait(&mut scheduler, &blocked).unwrap();
        assert_eq!(fresh.reason, CandidateUnclassified);
        assert_ne!(fresh.checked_at_ms, 7);
        let cancelled = scheduler.cancel(blocked.clone()).unwrap().reply;
        let Reply::Job {
            status: Status::Cancelled,
            overlap_wait: None,
            audit: Some(audit),
            ..
        } = cancelled
        else {
            panic!("cancelled Grant denial must have no live wait");
        };
        assert!(audit.second_slot_advice.is_none());
        let record = scheduler.storage.read(&blocked).unwrap().unwrap();
        assert!(record.audit.unwrap().second_slot_advice.is_none());
        assert!(wait(&mut scheduler, &head).is_none());
        let holder = scheduler.holders.remove(&previous).unwrap();
        scheduler.holders.insert(held.clone(), holder);
        let probes = std::cell::Cell::new(0);
        scheduler
            .advance_with(
                || start,
                || {
                    probes.set(probes.get() + 1);
                    let mut memory = observed(1, Level::Normal, 100);
                    memory.sampled_unix_ms = 42;
                    Resources {
                        memory,
                        cpu: Some(CpuTicks([100, 10, 0, 0])),
                    }
                },
                must_not_read_first_pressure,
            )
            .unwrap();
        assert!(wait(&mut scheduler, &blocked).is_none());
        let after_replacement = wait(&mut scheduler, &head).unwrap();
        if profile == "interactive" {
            assert_eq!(probes.get(), 0);
            assert_eq!(after_replacement.reason, ReserveBudget);
        } else {
            assert_eq!(
                probes.get(),
                1,
                "pure FIFO denial must leave the first due sample available"
            );
            assert_eq!(after_replacement.reason, HostEvidenceUnavailable);
            assert_eq!(after_replacement.checked_at_ms, 42);
            scheduler
                .advance_with(|| start, must_not_sample, must_not_read_first_pressure)
                .unwrap();
            assert_eq!(wait(&mut scheduler, &head).unwrap().checked_at_ms, 42);
        }

        let queued = |scheduler: &Scheduler, id| {
            matches!(
                scheduler.storage.read(id).unwrap().unwrap().phase,
                Phase::Queued
            )
        };
        let at = |scheduler: &mut Scheduler, second, level, out_pages, idle, active| {
            scheduler
                .advance_with(
                    || start + Duration::from_secs(second),
                    || Resources {
                        memory: observed(second, level, out_pages),
                        cpu: Some(CpuTicks([idle, active, 0, 0])),
                    },
                    must_not_read_first_pressure,
                )
                .unwrap();
            assert!(queued(scheduler, &tail));
            assert_eq!(fs::read(&held_path).unwrap(), original_held);
        };
        for (second, level, out_pages, idle, active, expected) in [
            (14, Level::Normal, 100, 1400, 140, HostEvidenceUnavailable), // stale
            (15, Level::Warning, 100, 1500, 150, Pressure),
            (16, Level::Normal, 100, 1600, 160, HostEvidenceUnavailable),
            (17, Level::Normal, 101, 1700, 170, Paging),
            (18, Level::Normal, 90, 1800, 180, HostEvidenceUnavailable), // paging rollback
            (19, Level::Normal, 102, 1900, 190, HostEvidenceUnavailable), // rebaseline
            (20, Level::Normal, 102, 1901, 290, CpuHeadroom),
            (21, Level::Normal, 102, 1900, 291, CpuEvidenceUnavailable), // CPU rollback
            (22, Level::Normal, 102, 2000, 300, CpuEvidenceUnavailable), // rebaseline
            (23, Level::Normal, 102, 2000, 300, CpuEvidenceUnavailable), // zero ticks
        ] {
            at(&mut scheduler, second, level, out_pages, idle, active);
            assert!(queued(&scheduler, &head), "{profile}, second {second}");
            let expected = if profile == "interactive" {
                ReserveBudget
            } else {
                expected
            };
            assert_eq!(
                wait(&mut scheduler, &head).map(|wait| wait.reason),
                Some(expected),
                "{profile}, second {second}"
            );
            assert!(wait(&mut scheduler, &tail).is_none());
        }
        at(&mut scheduler, 24, Level::Normal, 102, 2100, 301);
        if profile == "interactive" {
            assert!(queued(&scheduler, &head));
            assert_eq!(scheduler.holders.len(), 1);
        } else {
            assert_eq!(scheduler.holders.len(), 2);
            let granted = scheduler.storage.read(&head).unwrap().unwrap();
            assert!(matches!(granted.phase, Phase::Granted));
            let link = granted.paired_grant.unwrap();
            assert!(link.slot == GrantSlot::First);
            assert_eq!((link.peer_id, link.peer_nonce), (held, [2; 16]));
            // The unit-test executable does not implement the private owner
            // entry point. Reap its failed handoff without touching the grant.
            for owner in &mut scheduler.owners {
                owner.child.wait().unwrap();
            }
        }
    }
}
