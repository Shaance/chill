#[cfg(not(target_os = "macos"))]
pub fn report(_root: &std::path::Path, _id: &str) -> serde_json::Value {
    serde_json::json!({"state": "unsupported", "action": "none"})
}

#[cfg(any(target_os = "macos", test))]
fn coverage(entries: &[serde_json::Value], current_boot: bool) -> serde_json::Value {
    use serde_json::json;

    let current = current_boot.then(|| {
        let mut confirmed_live = 0;
        let mut footprint_available = 0;
        let mut departed_or_replaced = 0;
        let mut unresolved = 0;
        for entry in entries {
            match entry["state"].as_str() {
                Some("verified-alive") => {
                    confirmed_live += 1;
                    if entry["physical_footprint_bytes"].as_u64().is_some() {
                        footprint_available += 1;
                    }
                }
                Some("zombie" | "gone" | "pid-reused") => departed_or_replaced += 1,
                _ => unresolved += 1,
            }
        }
        json!({
            "confirmed_live": confirmed_live,
            "footprint_available": footprint_available,
            "footprint_unavailable": confirmed_live - footprint_available,
            "departed_or_replaced": departed_or_replaced,
            "unresolved": unresolved,
        })
    });
    json!({
        "recorded": entries.len(),
        "current": current,
    })
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        ffi::CString,
        fs::File,
        io::{self, Read},
        path::Path,
    };

    use serde_json::{Value, json};

    use crate::{
        execution::{
            attempt_owner::Identity,
            helper_observation::{
                BirthIdentity,
                darwin::{Liveness, recheck},
                sidecar,
            },
        },
        incident::{open_private_root, open_regular_child},
        pressure_report::read_bounded_report,
        protocol::Phase,
        recovery::BootEvidence,
        storage::{Record, observation_name},
    };

    pub fn report(root: &Path, id: &str) -> Value {
        match read_report(root, id) {
            Ok(Some(report)) => report,
            Ok(None) => json!({"state": "not-recorded", "action": "none"}),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                json!({"state": "not-recorded", "action": "none"})
            }
            Err(_) => json!({"state": "unavailable", "action": "none"}),
        }
    }

    fn read_report(root: &Path, id: &str) -> io::Result<Option<Value>> {
        let root = open_private_root(root)?;
        let name = CString::new(format!("{id}.json")).expect("validated job ID contains no NUL");
        let record = read_record(&root, &name)?;
        if expired(&record) {
            return Ok(Some(expired_report()));
        }
        if !matches!(record.phase, Phase::Exited { .. }) {
            return Ok(None);
        }

        let Some(nonce) = record.nonce else {
            return Ok(None);
        };
        let identity = Identity {
            id: id.to_owned(),
            nonce,
        };
        let observed = open_regular_child(&root, &observation_name(id, nonce))
            .ok()
            .and_then(|file| sidecar::read(file, &identity).ok().flatten());
        // Expiry or replacement can occur while reading the optional evidence.
        // The latest row must still retain diagnostics for this exact receipt.
        let Ok(latest) = read_record(&root, &name) else {
            return Ok(Some(unknown_report()));
        };
        if expired(&latest) {
            return Ok(Some(expired_report()));
        }
        let Some(observed) = observed.filter(|_| {
            latest.retains_observation(nonce) && matches!(latest.phase, Phase::Exited { .. })
        }) else {
            return Ok(Some(unknown_report()));
        };
        let current = current_boot(&root);
        let boot_state = match current.as_ref() {
            Some(boot) if boot == &observed.boot => "current-boot",
            Some(_) => "stale-boot",
            None => "unknown-boot",
        };
        let queried_unix_ms = crate::execution::now_ms();
        let entries: Vec<_> = observed
            .ids
            .into_iter()
            .map(|identity| {
                if boot_state == "current-boot" {
                    entry(identity, recheck(identity))
                } else {
                    json!({"pid": identity.pid, "state": boot_state})
                }
            })
            .collect();
        Ok(Some(json!({
            "state": boot_state,
            "queried_unix_ms": queried_unix_ms,
            "authority": "none",
            "provenance": "observed-in-owned-group",
            "truncated": observed.truncated,
            "coverage": super::coverage(&entries, boot_state == "current-boot"),
            "action": "none",
            "footprint_caveat": "Per-process physical footprint can include shared pages and does not estimate reclaimable bytes.",
            "entries": entries,
        })))
    }

    fn read_record(root: &File, name: &std::ffi::CStr) -> io::Result<Record> {
        let file = open_regular_child(root, name)?;
        Ok(serde_json::from_slice(&read_bounded_report(file))?)
    }

    fn expired(record: &Record) -> bool {
        record.audit.is_none() && !matches!(record.phase, Phase::Queued | Phase::Granted)
    }

    fn expired_report() -> Value {
        json!({"state": "diagnostics-not-retained", "observation": "unknown", "action": "none"})
    }

    fn unknown_report() -> Value {
        json!({"state": "unavailable", "observation": "unknown", "action": "none"})
    }

    fn current_boot(root: &File) -> Option<BootEvidence> {
        let mut file = open_regular_child(root, c"salt").ok()?;
        let mut salt = [0; 32];
        file.read_exact(&mut salt).ok()?;
        if file.read(&mut [0; 1]).ok()? != 0 {
            return None;
        }
        BootEvidence::read(&salt)
    }

    fn entry(identity: BirthIdentity, liveness: Liveness) -> Value {
        let state = match liveness {
            Liveness::Alive {
                physical_footprint_bytes,
            } => {
                return json!({
                    "pid": identity.pid,
                    "state": "verified-alive",
                    "physical_footprint_bytes": physical_footprint_bytes,
                });
            }
            Liveness::Zombie => "zombie",
            Liveness::Gone => "gone",
            Liveness::PidReused => "pid-reused",
            Liveness::Inaccessible => "inaccessible",
            Liveness::Unknown => "unknown",
        };
        json!({"pid": identity.pid, "state": state})
    }
}

#[cfg(target_os = "macos")]
pub use macos::report;

#[cfg(test)]
mod tests {
    use super::coverage;
    use serde_json::json;

    #[test]
    fn helper_coverage_partitions_retained_rows_and_counts_measured_zero() {
        let entries = [
            json!({"state": "verified-alive", "physical_footprint_bytes": 0}),
            json!({"state": "verified-alive", "physical_footprint_bytes": 8192}),
            json!({"state": "verified-alive", "physical_footprint_bytes": null}),
            json!({"state": "gone"}),
            json!({"state": "zombie"}),
            json!({"state": "pid-reused"}),
            json!({"state": "inaccessible"}),
            json!({"state": "unknown"}),
        ];
        assert_eq!(
            coverage(&entries, true),
            json!({
                "recorded": 8,
                "current": {
                    "confirmed_live": 3,
                    "footprint_available": 2,
                    "footprint_unavailable": 1,
                    "departed_or_replaced": 3,
                    "unresolved": 2,
                },
            }),
        );
        assert_eq!(
            coverage(&[], true),
            json!({
                "recorded": 0,
                "current": {
                    "confirmed_live": 0,
                    "footprint_available": 0,
                    "footprint_unavailable": 0,
                    "departed_or_replaced": 0,
                    "unresolved": 0,
                },
            }),
        );
    }
}
