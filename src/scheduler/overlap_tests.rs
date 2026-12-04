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
    let classified = Classified {
        executable: "/unused/cargo".into(),
        estimate: serde_json::from_value(json!({"memory_bytes":1, "scratch_bytes":1})).unwrap(),
    };
    let mut holder = Holder::new();
    // Seed the scheduler's incumbent view without starting or probing a process.
    holder.state = HolderState::Reported(Status::Running { pid: 1 });
    holder.next_probe = None;
    holder.estimate = Some(classified.estimate);
    scheduler.holders.insert(incumbent, holder);
    scheduler
        .submit_with(
            contender.clone(),
            Invocation {
                cwd: b"/".to_vec(),
                argv: vec![b"cargo".to_vec(), b"build".to_vec(), b"-j1".to_vec()],
                env: vec![],
            },
            None,
            None,
            Some(classified),
            || panic!("Observe compares host readings only at the second-slot decision"),
        )
        .unwrap();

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
            .advance_with(start + Duration::from_secs(second), || Resources {
                memory: sample,
                cpu: Some(CpuTicks(ticks)),
            })
            .unwrap();
    }

    let request = Request::Observe {
        id: contender,
        output: false,
    };
    let reply = scheduler.handle(request, None, None, None).unwrap().reply;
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
            peer_id: previous,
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
        let wait = |scheduler: &Scheduler, id| {
            let record = scheduler.storage.read(id).unwrap().unwrap();
            let Reply::Job { overlap_wait, .. } =
                scheduler.response(id, &record, false).unwrap().reply
            else {
                panic!("queued head must have a job status");
            };
            overlap_wait
        };
        use OverlapWaitReason::*;
        scheduler.holders.get_mut(&held).unwrap().estimate = None;
        scheduler.advance_with(start, must_not_sample).unwrap();
        assert_eq!(
            wait(&scheduler, &blocked).unwrap().reason,
            IncumbentEstimateUnavailable
        );
        scheduler.holders.get_mut(&held).unwrap().estimate = Some(estimate);
        scheduler.advance_with(start, must_not_sample).unwrap();
        assert_eq!(
            wait(&scheduler, &blocked).unwrap().reason,
            CandidateUnclassified
        );

        // A repeated pure denial does not pretend to be a new observation.
        scheduler.overlap_wait.as_mut().unwrap().2.checked_at_ms = 7;
        let blocked_record = root.path().join(format!("{blocked}.json"));
        let original_blocked = fs::read(&blocked_record).unwrap();
        scheduler.advance_with(start, must_not_sample).unwrap();
        assert_eq!(wait(&scheduler, &blocked).unwrap().checked_at_ms, 7);
        assert_eq!(fs::read(&blocked_record).unwrap(), original_blocked);
        assert!(wait(&scheduler, &head).is_none());

        let cancelled = scheduler.cancel(blocked.clone()).unwrap().reply;
        assert!(matches!(
            cancelled,
            Reply::Job {
                status: Status::Cancelled,
                ..
            }
        ));
        let probes = std::cell::Cell::new(0);
        scheduler
            .advance_with(start, || {
                probes.set(probes.get() + 1);
                let mut memory = observed(1, Level::Normal, 100);
                memory.sampled_unix_ms = 42;
                Resources {
                    memory,
                    cpu: Some(CpuTicks([100, 10, 0, 0])),
                }
            })
            .unwrap();
        assert!(scheduler.overlap_wait_for(&blocked).is_none());
        let after_replacement = wait(&scheduler, &head).unwrap();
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
            scheduler.advance_with(start, must_not_sample).unwrap();
            assert_eq!(wait(&scheduler, &head).unwrap().checked_at_ms, 42);
        }

        let queued = |scheduler: &Scheduler, id| {
            matches!(
                scheduler.storage.read(id).unwrap().unwrap().phase,
                Phase::Queued
            )
        };
        let at = |scheduler: &mut Scheduler, second, level, out_pages, idle, active| {
            scheduler
                .advance_with(start + Duration::from_secs(second), || Resources {
                    memory: observed(second, level, out_pages),
                    cpu: Some(CpuTicks([idle, active, 0, 0])),
                })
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
                wait(&scheduler, &head).map(|wait| wait.reason),
                Some(expected),
                "{profile}, second {second}"
            );
            assert!(scheduler.overlap_wait_for(&tail).is_none());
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
