use std::{
    collections::{BTreeMap, HashSet},
    io,
};

use crate::{
    protocol::Phase,
    storage::{GrantSlot, Record, Storage},
};

#[cfg(target_os = "macos")]
use crate::protocol::Admission;
#[cfg(any(target_os = "macos", test))]
use crate::recovery::BootEvidence;

#[cfg(any(target_os = "macos", test))]
use super::holder;
use super::unresolved_grant;

fn recorded_grant(record: &Record) -> bool {
    record.nonce.is_some()
        && matches!(
            record.phase,
            Phase::Granted | Phase::Exited { .. } | Phase::SpawnFailed(_) | Phase::Abandoned
        )
}

// Validate the full image before adopting receipts, repairing commits or starting
// the listener. Authentic pairs can drain even when current admission capacity is one.
pub(super) fn recovery_records(
    storage: &Storage,
    ids: Vec<String>,
) -> io::Result<BTreeMap<String, Record>> {
    let mut records = BTreeMap::new();
    let mut nonces = HashSet::new();
    for id in ids {
        let record = storage
            .read(&id)?
            .ok_or_else(|| io::Error::other("missing job record"))?;
        if record.nonce.is_some_and(|nonce| !nonces.insert(nonce)) {
            return Err(crate::invalid("state contains a duplicate launch nonce"));
        }
        if records.insert(id, record).is_some() {
            return Err(crate::invalid("state contains a duplicate job ID"));
        }
    }

    let mut first = None;
    let mut second = None;
    for (id, record) in &records {
        if let Some(grant) = &record.paired_grant {
            let peer = records.get(&grant.peer_id).filter(|peer| {
                recorded_grant(peer)
                    && peer.nonce == Some(grant.peer_nonce)
                    && peer.grant_slot() == grant.slot.other()
                    && !links_to(peer, id)
            });
            if !recorded_grant(record) || peer.is_none() || id == &grant.peer_id {
                return Err(crate::invalid("invalid paired launch grant"));
            }
        }
        if unresolved_grant(record) {
            let slot = match record.grant_slot() {
                GrantSlot::First => &mut first,
                GrantSlot::Second => &mut second,
            };
            if slot.replace((id, record)).is_some() {
                return Err(io::Error::other(
                    "state contains multiple unresolved launches in one slot",
                ));
            }
        }
    }
    if let (Some((first_id, first)), Some((second_id, second))) = (first, second)
        && !links_to(first, second_id)
        && !links_to(second, first_id)
    {
        return Err(crate::invalid("unrelated unresolved paired launches"));
    }
    Ok(records)
}

fn links_to(record: &Record, peer_id: &str) -> bool {
    record
        .paired_grant
        .as_ref()
        .is_some_and(|grant| grant.peer_id == peer_id)
}

pub(super) fn interrupted_releases(
    storage: &Storage,
    records: &BTreeMap<String, Record>,
) -> io::Result<(Option<String>, HashSet<String>)> {
    let mut pending = HashSet::new();
    for intent in storage.release_intents()? {
        validate_release_grant(records.get(&intent.id), intent.nonce)?;
        if !pending.insert(intent.id) {
            return Err(crate::invalid("state contains duplicate release intents"));
        }
    }
    let legacy = storage.legacy_release_intent()?;
    if let Some(id) = &legacy {
        let record = records.get(id);
        validate_release_grant(record, record.and_then(|value| value.nonce))?;
    }
    Ok((legacy, pending))
}

pub(super) fn validate_release_grant(
    record: Option<&Record>,
    nonce: Option<[u8; 16]>,
) -> io::Result<()> {
    let record = record
        .filter(|record| {
            matches!(record.phase, Phase::Granted)
                || (!matches!(record.phase, Phase::Queued) && nonce.is_some())
        })
        .ok_or_else(|| crate::invalid("release intent has no launch grant"))?;
    if record.nonce != nonce {
        return Err(crate::invalid("release intent does not match grant"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn retire_offline(storage: &Storage) -> io::Result<()> {
    storage.admission()?;
    if let Some(blocker) = retirement_blocker(storage, storage.boot_evidence().as_ref())? {
        return Err(io::Error::other(blocker));
    }
    storage.write_admission(Admission::Retiring)
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn retirement_blocker(
    storage: &Storage,
    boot: Option<&BootEvidence>,
) -> io::Result<Option<String>> {
    let records = recovery_records(storage, storage.ids()?)?;
    let (legacy, pending) = interrupted_releases(storage, &records)?;
    for (id, record) in records {
        if matches!(record.phase, Phase::Queued) {
            return Ok(Some(format!(
                "service is not idle; queued job {id} needs recovery"
            )));
        }
        if !matches!(record.phase, Phase::Granted) {
            continue;
        }
        let original = record.boot.as_ref();
        let verified = boot
            .zip(original)
            .is_some_and(|(current, initial)| current.verifies_reboot(initial));
        if verified {
            if !pending.contains(&id) && legacy.as_ref() != Some(&id) {
                continue;
            }
            if record.release.is_some() {
                // The reboot proves the original owner ended. Confirm the exact
                // saved decision before retiring with its marker still present.
                storage.sync_directory()?;
                continue;
            }
        }
        if !holder::has_terminal_receipt(storage, &id, &record)? {
            return Ok(Some(format!(
                "service is not idle; job {id} has an unresolved execution owner"
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::*;
    use crate::storage::observation_name;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn replay_preserves_the_core_when_optional_second_slot_advice_cannot_decode() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let id = "a".repeat(32);
        let row = serde_json::json!({
            "fingerprint": "fixture",
            "phase": "Cancelled",
            "audit": {
                "slot_occupied": true, "submitted_ms": 1, "granted_ms": null,
                "started_ms": null, "finished_ms": 2,
                "second_slot_advice": "advice-placeholder",
            }
        });
        let path = root.path().join(format!("{id}.json"));
        // Keep the lock across cases because parallel tests can briefly inherit it at fork.
        let mut storage = Storage::lock(root.path()).unwrap();
        for (advice, expected, inputs_recorded) in [
            (
                r#"{"check":{"decision":"eligible"},"checked_at_ms":11}"#,
                Some(11),
                false,
            ),
            (
                r#"{"check":{"decision":"eligible"},"checked_at_ms":12,"inputs":{}}"#,
                Some(12),
                true,
            ),
            (
                r#"{"check":{"decision":"eligible"},"checked_at_ms":13,"inputs":{"cpu":{"idle_ticks":1e9999}}}"#,
                Some(13),
                false,
            ),
            (
                r#"{"check":{"decision":"unrecognized"},"checked_at_ms":1}"#,
                None,
                false,
            ),
            (
                r#"{"check":{"decision":"eligible"},"checked_at_ms":1e9999}"#,
                None,
                false,
            ),
        ] {
            fs::write(
                &path,
                row.to_string().replace("\"advice-placeholder\"", advice),
            )
            .unwrap();
            let scheduler = Scheduler::replay(storage, None).unwrap();
            let record = scheduler.storage.read(&id).unwrap().unwrap();
            assert!(matches!(record.phase, Phase::Cancelled));
            let audit = record.audit.unwrap();
            assert_eq!(audit.finished_ms, Some(2));
            assert_eq!(
                audit.second_slot_advice.map(|advice| advice.checked_at_ms),
                expected
            );
            assert_eq!(
                audit
                    .second_slot_advice
                    .and_then(|advice| advice.inputs)
                    .is_some(),
                inputs_recorded
            );
            storage = scheduler.storage;
        }
        let mut invalid_core = row;
        invalid_core["phase"] = serde_json::json!("unknown");
        fs::write(path, invalid_core.to_string()).unwrap();
        assert!(Scheduler::replay(storage, None).is_err());
    }

    #[test]
    fn replay_keeps_both_slots_when_the_second_slot_outlives_its_peer() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let (a, b, c) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
        let record = |nonce, phase, paired_grant| Record {
            fingerprint: "fixture".into(),
            owner: None,
            phase,
            audit: None,
            boot: None,
            release: None,
            release_boot: None,
            nonce: Some(nonce),
            paired_grant,
        };
        let terminal = Phase::Exited {
            outcome: crate::protocol::Outcome::Exit(0),
            truncated: false,
            incomplete: false,
            cancel_requested: None,
        };
        storage.write(&a, &record([1; 16], terminal, None)).unwrap();
        let first_pair = PairedGrant {
            slot: GrantSlot::Second,
            peer_id: a,
            peer_nonce: [1; 16],
        };
        storage
            .write(&b, &record([2; 16], Phase::Granted, Some(first_pair)))
            .unwrap();

        let next_pair = PairedGrant {
            slot: GrantSlot::First,
            peer_id: b.clone(),
            peer_nonce: [2; 16],
        };
        storage
            .write(&c, &record([3; 16], Phase::Granted, Some(next_pair)))
            .unwrap();

        let snapshot = |id| fs::read(root.path().join(format!("{id}.json"))).unwrap();
        let original = (snapshot(&b), snapshot(&c));
        assert!(
            retirement_blocker(&storage, None).unwrap().is_some(),
            "a linked grant still needs proof of settlement"
        );
        let scheduler = Scheduler::replay(storage, None).unwrap();
        assert_eq!(scheduler.holders.keys().collect::<Vec<_>>(), [&b, &c]);
        assert_eq!((snapshot(&b), snapshot(&c)), original);
    }

    #[test]
    fn malformed_observation_names_and_payloads_cannot_change_core_replay() {
        use serde_json::json;

        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let identity = attempt_owner::Identity {
            id: "a".repeat(32),
            nonce: 0x0011_2233_4455_6677_8899_aabb_ccdd_eeff_u128.to_be_bytes(),
        };
        let mut row =
            json!({"fingerprint": "fixture", "phase": "Granted", "nonce": identity.nonce});
        row["audit"] = json!({"slot_occupied": true, "submitted_ms": 1});
        fs::write(
            root.path().join(format!("{}.json", identity.id)),
            row.to_string(),
        )
        .unwrap();
        let attempt = root.path().join(&identity.id);
        fs::create_dir(&attempt).unwrap();
        let unknown_name = root.path().join("observation.invalid.json");
        fs::write(&unknown_name, b"malformed optional namespace member").unwrap();
        let write_leaf = |name: &str| {
            let path = root.path().join(name);
            fs::write(&path, b"malformed observation").unwrap();
            path
        };
        let ignored = [
            "observation.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.10112233445566778899AABBCCDDEEFF",
            "observation.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.0011",
            "observation.gaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.00112233445566778899aabbccddeeff",
        ]
        .map(&write_leaf);
        let name = observation_name(&identity.id, identity.nonce);
        let leaf = "observation.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.00112233445566778899aabbccddeeff";
        let exact_name = root.path().join(leaf);
        fs::write(&exact_name, b"malformed exact observation").unwrap();
        assert_eq!(name.to_bytes(), leaf.as_bytes());
        let exact = (identity.id.clone(), identity.nonce);
        assert_eq!(storage.replay_inventory().unwrap().observations, [exact]);
        let stale = [
            "observation.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.00112233445566778899aabbccddeeff",
            "observation.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.00112233445566778899aabbccddee00",
        ]
        .map(&write_leaf);
        assert!(unresolved_grant(
            &storage.read(&identity.id).unwrap().unwrap()
        ));
        assert!(retirement_blocker(&storage, None).unwrap().is_some());

        let capture = json!({"seen": 0, "kept": 0, "state": "Complete"});
        let receipt = json!([
            &identity,
            {"Exited": {
                "outcome": {"Exit": 41}, "captures": [capture, capture],
                "started_ms": 1, "finished_ms": 2,
            }},
        ])
        .to_string();
        let receipt_path = attempt.join("receipt");
        fs::write(&receipt_path, &receipt).unwrap();
        assert!(retirement_blocker(&storage, None).unwrap().is_none());

        let scheduler = Scheduler::replay(storage, None).unwrap();
        assert!(scheduler.holders.is_empty());
        let recovered = scheduler.storage.read(&identity.id).unwrap().unwrap();
        assert!(matches!(
            recovered.phase,
            Phase::Exited {
                outcome: crate::protocol::Outcome::Exit(41),
                ..
            }
        ));
        assert_eq!(recovered.nonce, Some(identity.nonce));
        assert_eq!(fs::read_to_string(receipt_path).unwrap(), receipt);
        assert!(exact_name.is_file() && unknown_name.is_file());
        assert!(ignored.iter().all(|path| path.is_file()));
        assert!(stale.iter().all(|path| !path.exists()));
    }

    #[test]
    fn invalid_release_marker_prevents_optional_observation_cleanup() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let identity = attempt_owner::Identity {
            id: "a".repeat(32),
            nonce: [1; 16],
        };
        let name = observation_name(&identity.id, identity.nonce);
        let path = root.path().join(name.to_str().unwrap());
        fs::write(&path, b"optional orphan").unwrap();
        fs::write(root.path().join("release-intent"), b"malformed").unwrap();
        assert!(Scheduler::replay(storage, None).is_err());
        assert_eq!(fs::read(path).unwrap(), b"optional orphan");
    }

    #[test]
    fn expired_sidecars_are_pruned_on_replay_without_record_bookkeeping() {
        use crate::execution::helper_observation::sidecar;
        use serde_json::json;

        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let identity = attempt_owner::Identity {
            id: "a".repeat(32),
            nonce: [1; 16],
        };
        let record: Record = serde_json::from_value(json!({
            "fingerprint": "fixture", "nonce": identity.nonce,
            "phase": {"Exited": {"outcome": {"Exit": 41}, "truncated": false}},
            "audit": {"slot_occupied": false, "submitted_ms": 1, "finished_ms": 2},
        }))
        .unwrap();
        storage.write(&identity.id, &record).unwrap();
        let name = observation_name(&identity.id, identity.nonce);
        let observation = root.path().join(name.to_str().unwrap());
        // The collision prevents unlink, while expiry still commits.
        fs::create_dir(&observation).unwrap();
        let mut history = History::default();
        history.restore(&storage, identity.id.clone(), 2);
        for counter in 0..16 {
            history.remember(&storage, format!("{counter:032x}"), 3 + counter);
        }
        assert!(storage.read(&identity.id).unwrap().unwrap().audit.is_none());

        // A failed optional unlink cannot block a real startup.
        let scheduler = Scheduler::replay(storage, None).unwrap();
        assert!(observation.is_dir());
        let record_path = root.path().join(format!("{}.json", identity.id));
        let expired_row = fs::read(&record_path).unwrap();

        fs::remove_dir(&observation).unwrap();
        let descriptor = sidecar::reserve(&File::open(root.path()).unwrap(), &identity).unwrap();
        let scheduler = Scheduler::replay(scheduler.storage, None).unwrap();
        drop(descriptor);
        assert!(!observation.exists());
        assert_eq!(fs::read(record_path).unwrap(), expired_row);
        let recovered = scheduler.storage.read(&identity.id).unwrap().unwrap();
        assert!(matches!(
            recovered.phase,
            Phase::Exited {
                outcome: crate::protocol::Outcome::Exit(41),
                ..
            }
        ));
    }

    #[test]
    fn retirement_requires_every_tracked_owner_to_match_its_settled_attempt() {
        use crate::execution::StreamCapture;
        use std::{os::unix::net::UnixListener, process::Command};

        let root = tempfile::Builder::new()
            .prefix("chill-r-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        storage.write_admission(Admission::Paused).unwrap();

        let expected = [
            attempt_owner::Identity {
                id: "a".repeat(32),
                nonce: [1; 16],
            },
            attempt_owner::Identity {
                id: "b".repeat(32),
                nonce: [2; 16],
            },
        ];
        for (slot, identity) in expected.iter().enumerate() {
            storage
                .write(
                    &identity.id,
                    &Record {
                        fingerprint: "helper-retirement".into(),
                        owner: None,
                        phase: Phase::Granted,
                        audit: None,
                        boot: None,
                        release: None,
                        release_boot: None,
                        nonce: Some(identity.nonce),
                        paired_grant: (slot == 1).then(|| PairedGrant {
                            slot: GrantSlot::Second,
                            peer_id: expected[0].id.clone(),
                            peer_nonce: expected[0].nonce,
                        }),
                    },
                )
                .unwrap();
        }
        let mut scheduler = Scheduler::replay(storage, None).unwrap();
        assert_eq!(scheduler.holders.len(), 2);
        for identity in &expected {
            let mut child = Command::new("/usr/bin/true").spawn().unwrap();
            // Retire runs before the next owner sweep. The socket and the
            // durable records, not the fixture child's exit, drive this test.
            child.wait().unwrap();
            scheduler.owners.push(OwnerProcess {
                child,
                identity: attempt_owner::Identity {
                    id: identity.id.clone(),
                    nonce: identity.nonce,
                },
            });
        }

        let sockets = expected
            .each_ref()
            .map(|identity| identity.socket(root.path()));
        let [first, second] = sockets
            .each_ref()
            .map(|socket| UnixListener::bind(socket).unwrap());
        let save_exit = |identity: &attempt_owner::Identity| {
            let attempt = root.path().join(&identity.id);
            fs::create_dir(&attempt).unwrap();
            let capture = StreamCapture {
                seen: 0,
                kept: 0,
                state: Capture::Complete,
            };
            let result = attempt_owner::AttemptResult::Exited {
                outcome: crate::protocol::Outcome::Exit(0),
                captures: [capture; 2],
                started_ms: 1,
                finished_ms: 2,
                cancel_requested: None,
                observed_memory: None,
            };
            crate::storage::replace(
                &File::open(&attempt).unwrap(),
                &attempt.join("receipt"),
                &serde_json::to_vec(&(identity, result)).unwrap(),
            )
            .unwrap();
        };

        save_exit(&expected[0]);
        scheduler
            .refresh_holder(&expected[0].id, Control::Status)
            .unwrap();
        drop(first);
        fs::remove_file(&sockets[0]).unwrap();
        assert_eq!(
            scheduler.holders.keys().collect::<Vec<_>>(),
            [&expected[1].id]
        );
        assert!(matches!(scheduler.retire().unwrap().reply, Reply::Error(_)));

        save_exit(&expected[1]);
        scheduler
            .refresh_holder(&expected[1].id, Control::Status)
            .unwrap();
        assert!(scheduler.holders.is_empty());
        assert!(matches!(scheduler.retire().unwrap().reply, Reply::Error(_)));
        drop(second);
        fs::remove_file(&sockets[1]).unwrap();

        let record_path = root.path().join(format!("{}.json", expected[1].id));
        let mut settled = scheduler.storage.read(&expected[1].id).unwrap().unwrap();
        assert!(matches!(settled.phase, Phase::Exited { .. }));
        fs::remove_file(record_path).unwrap();
        assert!(matches!(scheduler.retire().unwrap().reply, Reply::Error(_)));
        settled.nonce = Some([3; 16]);
        scheduler.storage.write(&expected[1].id, &settled).unwrap();
        assert!(matches!(scheduler.retire().unwrap().reply, Reply::Error(_)));

        settled.nonce = Some(expected[1].nonce);
        scheduler.storage.write(&expected[1].id, &settled).unwrap();
        assert!(matches!(
            scheduler.retire().unwrap().reply,
            Reply::Admission(Some(Admission::Retiring))
        ));
        assert_eq!(scheduler.owners.len(), 2);
    }

    #[test]
    fn unresolved_legacy_grant_blocks_online_and_offline_retirement() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let id = "a".repeat(32);
        storage.write_admission(Admission::Paused).unwrap();
        storage
            .write(
                &id,
                &Record {
                    fingerprint: "legacy-fixture".into(),
                    owner: None,
                    phase: Phase::Granted,
                    audit: None,
                    boot: None,
                    release: None,
                    release_boot: None,
                    nonce: None,
                    paired_grant: None,
                },
            )
            .unwrap();

        assert!(
            retirement_blocker(&storage, None)
                .unwrap()
                .unwrap()
                .contains(&id)
        );
        let mut scheduler = Scheduler::replay(storage, None).unwrap();
        assert!(scheduler.holders.contains_key(&id));
        assert!(matches!(scheduler.retire().unwrap().reply, Reply::Error(_)));
        assert!(scheduler.storage.admission().unwrap() == Admission::Paused);
    }

    #[test]
    fn retirement_with_unreadable_receipt_requires_fresh_reboot_evidence() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let id = "a".repeat(32);
        let original = BootEvidence::new(&[7; 32], b"host", b"first boot");
        let rebooted = BootEvidence::new(&[7; 32], b"host", b"second boot");
        let foreign = BootEvidence::new(&[7; 32], b"other host", b"second boot");
        let mut record = Record {
            fingerprint: "retirement-fixture".into(),
            owner: None,
            phase: Phase::Granted,
            audit: None,
            boot: Some(original.clone()),
            release: Some(Release {
                origin: ReleaseOrigin::VerifiedReboot,
                released_ms: 1,
            }),
            release_boot: Some(rebooted.clone()),
            nonce: Some([1; 16]),
            paired_grant: None,
        };
        storage.write(&id, &record).unwrap();
        let attempt = root.path().join(&id);
        fs::create_dir(&attempt).unwrap();
        fs::write(attempt.join("receipt"), b"malformed receipt").unwrap();
        let receipt_error = holder::has_terminal_receipt(&storage, &id, &record)
            .unwrap_err()
            .kind();

        assert!(
            retirement_blocker(&storage, Some(&rebooted))
                .unwrap()
                .is_none()
        );
        for (case, observed) in [
            ("same boot despite saved reboot release", Some(&original)),
            ("foreign host", Some(&foreign)),
            ("missing current evidence", None),
        ] {
            let error = retirement_blocker(&storage, observed).unwrap_err();
            assert_eq!(error.kind(), receipt_error, "{case}");
        }

        storage.write_release_intent(&id, record.nonce).unwrap();
        record.release_boot = None;
        for origin in [
            ReleaseOrigin::VerifiedReboot,
            ReleaseOrigin::Operator {
                offer: "b".repeat(32),
                peer_uid: 0,
            },
        ] {
            record.release = Some(Release {
                origin,
                released_ms: 2,
            });
            storage.write(&id, &record).unwrap();
            let record_path = root.path().join(format!("{id}.json"));
            let saved = fs::read(&record_path).unwrap();
            assert!(
                retirement_blocker(&storage, Some(&rebooted))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(fs::read(&record_path).unwrap(), saved);
            assert!(storage.release_intent(&id).unwrap().is_some());
            for observed in [Some(&original), Some(&foreign), None] {
                assert_eq!(
                    retirement_blocker(&storage, observed).unwrap_err().kind(),
                    receipt_error
                );
            }
        }

        let receipt = attempt.join("receipt");
        fs::remove_file(&receipt).unwrap();
        record.release = None;
        storage.write(&id, &record).unwrap();
        assert!(
            retirement_blocker(&storage, Some(&rebooted))
                .unwrap()
                .is_some_and(|message| message.contains("unresolved execution owner"))
        );
        let identity = attempt_owner::Identity {
            id: id.clone(),
            nonce: record.nonce.unwrap(),
        };
        fs::write(
            &receipt,
            serde_json::to_vec(&(identity, attempt_owner::AttemptResult::NotLaunched)).unwrap(),
        )
        .unwrap();
        assert!(
            retirement_blocker(&storage, Some(&original))
                .unwrap()
                .is_none()
        );
        storage.clear_release_intent(&id);

        record.boot = None;
        record.nonce = None;
        record.release_boot = None;
        record.release = Some(Release {
            origin: ReleaseOrigin::Operator {
                offer: "b".repeat(32),
                peer_uid: 0,
            },
            released_ms: 2,
        });
        storage.write(&id, &record).unwrap();
        fs::write(root.path().join("release-intent"), &id).unwrap();
        assert!(
            retirement_blocker(&storage, Some(&rebooted))
                .unwrap()
                .is_some_and(|message| message.contains("unresolved execution owner"))
        );
        record.boot = Some(original);
        storage.write(&id, &record).unwrap();
        assert!(
            retirement_blocker(&storage, Some(&rebooted))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn replay_releases_only_a_verified_new_boot_of_the_original_host() {
        let original = BootEvidence::new(&[7; 32], b"host", b"first boot");
        let new_boot = BootEvidence::new(&[7; 32], b"host", b"second boot");
        let wrong_host = BootEvidence::new(&[7; 32], b"other host", b"second boot");
        for (saved, observed, interrupted, verified, stale_cleanup) in [
            (Some(&original), Some(&original), false, false, false),
            (Some(&original), Some(&wrong_host), false, false, false),
            (Some(&original), None, false, false, false),
            (None, Some(&new_boot), false, false, false),
            (Some(&original), Some(&new_boot), false, true, false),
            (Some(&original), Some(&new_boot), true, false, false),
            (Some(&original), Some(&new_boot), false, true, true),
        ] {
            let root = tempfile::tempdir().unwrap();
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let storage = Storage::lock(root.path()).unwrap();
            let a = "a".repeat(32);
            let b = "b".repeat(32);
            let invocation = || Invocation {
                cwd: b"/".to_vec(),
                argv: vec![b"/usr/bin/true".to_vec()],
                env: vec![],
            };
            let mut record = Record {
                fingerprint: storage.fingerprint(&invocation()).unwrap(),
                owner: None,
                phase: Phase::Queued,
                audit: Some(Audit {
                    slot_occupied: false,
                    submitted_ms: 1,
                    granted_ms: None,
                    started_ms: None,
                    finished_ms: None,
                    admission_preview: None,
                    observed_memory: None,
                    second_slot_advice: None,
                }),
                boot: None,
                release: None,
                release_boot: None,
                nonce: None,
                paired_grant: None,
            };
            let _unconsumed = storage.grant(&a, &mut record, 2, saved).unwrap();
            if interrupted {
                storage.write_release_intent(&a, record.nonce).unwrap();
            }
            let before = fs::read(root.path().join(format!("{a}.json"))).unwrap();
            let mut scheduler = Scheduler::replay(storage, observed.cloned()).unwrap();
            let retry = scheduler
                .submit(a.clone(), invocation(), None, None, None)
                .unwrap();
            let Reply::Job {
                status: Status::LaunchUnknown | Status::CannotVerify,
                recovery,
                ..
            } = retry.reply
            else {
                panic!("replay invented an outcome");
            };
            let durable = scheduler.storage.read(&a).unwrap().unwrap();
            assert!(matches!(durable.phase, Phase::Granted));
            assert!(durable.audit.unwrap().finished_ms.is_none());
            // A real reboot releases the owner even when the outcome stays
            // unknown. A stale or interrupted observation still blocks removal.
            let record_path = root.path().join(format!("{a}.json"));
            let before_retire = fs::read(&record_path).unwrap();
            if stale_cleanup {
                // Recreate the exact marker left by a failed best-effort unlink.
                scheduler
                    .storage
                    .write_release_intent(&a, durable.nonce)
                    .unwrap();
            }
            scheduler
                .handle(
                    Request::Admission(Some(Admission::Paused)),
                    None,
                    None,
                    None,
                )
                .unwrap();
            let retired = scheduler.retire().unwrap();
            if verified {
                assert!(matches!(
                    retired.reply,
                    Reply::Admission(Some(Admission::Retiring))
                ));
                assert!(matches!(
                    scheduler
                        .handle(Request::Admission(Some(Admission::Open)), None, None, None)
                        .unwrap()
                        .reply,
                    Reply::Error(_)
                ));
                // The CLI restores Paused under exclusive storage ownership
                // only after bootout. Exercise the resulting ordinary resume.
                scheduler.change_admission(Some(Admission::Paused)).unwrap();
                let resumed = scheduler
                    .handle(Request::Admission(Some(Admission::Open)), None, None, None)
                    .unwrap();
                assert!(matches!(
                    resumed.reply,
                    Reply::Admission(Some(Admission::Open))
                ));
            } else {
                assert!(matches!(retired.reply, Reply::Error(_)));
                scheduler
                    .handle(Request::Admission(Some(Admission::Open)), None, None, None)
                    .unwrap();
            }
            assert_eq!(fs::read(record_path).unwrap(), before_retire);
            if stale_cleanup {
                assert!(scheduler.storage.release_intent(&a).unwrap().is_some());
            }
            let next = scheduler.submit(b, invocation(), None, None, None).unwrap();
            if verified {
                assert!(matches!(recovery, Some(Recovery::Released(_))));
                assert!(
                    durable
                        .release_boot
                        .unwrap()
                        .verifies_reboot(&durable.boot.unwrap())
                );
                assert!(matches!(
                    durable.release.unwrap().origin,
                    ReleaseOrigin::VerifiedReboot
                ));
                assert!(matches!(
                    next.reply,
                    Reply::Job {
                        status: Status::Queued,
                        ..
                    }
                ));
            } else {
                assert!(matches!(recovery, Some(Recovery::Offer(_))));
                assert!(matches!(next.reply, Reply::Error(_)));
                assert_eq!(
                    fs::read(root.path().join(format!("{a}.json"))).unwrap(),
                    before
                );
            }
        }
    }
}
