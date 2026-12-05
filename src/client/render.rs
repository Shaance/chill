//! Human-readable CLI presentation of coordinator replies.

use std::io;

use crate::protocol::{
    AdmissionPreview, AdmissionWaitReason, Capture, HistoryMeasurement, ObservedMemory, Outcome,
    Owner, Paging, PreviewVerdict, RecentJob, RecentStatus, Recovery, Release, ReleaseOrigin,
    Reply, SecondSlotCheck, Status, TermAttempt, WorkloadHistory, WorkloadMemory,
};

pub(super) fn active(jobs: Vec<(String, Status, Option<Owner>)>) {
    for (id, status, owner) in jobs {
        println!(
            "{id} {} owner={}",
            describe(&status),
            Owner::label(owner.as_ref(), &id, &status)
        );
    }
}

/// Prints one job's status view; maps a non-job reply to a client error.
pub(super) fn job(id: &str, reply: Reply) -> io::Result<()> {
    let Reply::Job {
        status,
        saving_result,
        owner,
        audit,
        recovery,
        admission_wait,
        overlap_wait,
        critical_pressure_checked_at_ms,
        ..
    } = reply
    else {
        return Err(super::reply_error(reply));
    };
    let audit = audit.as_deref();
    let description = if saving_result {
        "saving-result".to_owned()
    } else {
        describe(&status)
    };
    print!("{id} {description}");
    if matches!(recovery, Some(Recovery::Offer(_))) {
        print!(" (slot blocked)");
    }
    if let Some(audit) = audit {
        let reason = if audit.slot_occupied {
            "slot-occupied"
        } else {
            "slot-available"
        };
        print!(" reason={reason} submitted_ms={}", audit.submitted_ms);
        for (label, timestamp) in [
            ("granted_ms", audit.granted_ms),
            ("started_ms", audit.started_ms),
            ("finished_ms", audit.finished_ms),
        ] {
            if let Some(timestamp) = timestamp {
                print!(" {label}={timestamp}");
            }
        }
        if let Some(preview) = audit.admission_preview {
            admission_preview(preview);
        } else if audit.second_slot_advice.is_none() {
            print!(" preview=unrecorded");
        }
        if let Some(advice) = audit.second_slot_advice {
            let result = match advice.check {
                SecondSlotCheck::Eligible => "eligible",
                SecondSlotCheck::Deferred { reason } => reason.label(),
                SecondSlotCheck::DiskBelowFloor => "disk_below_floor",
                SecondSlotCheck::DiskUnavailable => "disk_unavailable",
            };
            print!(
                " second_slot_advice={result} advice_checked_at_ms={}",
                advice.checked_at_ms
            );
            if let Some(pressure) = advice.pressure {
                print!(" advice_pressure={}", pressure.label());
            }
            if let Some(inputs) = advice.inputs {
                if let Some(paging) = inputs.paging {
                    print!(
                        " advice_paging_window_us={} advice_paging_page_bytes={} advice_swap_in_pages={} advice_swap_out_pages={} advice_max_swap_in_bytes_per_sec={} advice_max_swap_out_bytes_per_sec={}",
                        paging.interval_us,
                        paging.page_bytes,
                        paging.swap_in_pages,
                        paging.swap_out_pages,
                        paging.max_swap_in_bytes_per_sec,
                        paging.max_swap_out_bytes_per_sec,
                    );
                } else {
                    print!(" advice_paging=not_compared");
                }
                if let Some(cpu) = inputs.cpu {
                    print!(
                        " advice_cpu_idle_ticks={} advice_cpu_total_ticks={} advice_min_cpu_idle_basis_points={}",
                        cpu.idle_ticks, cpu.total_ticks, cpu.min_idle_basis_points,
                    );
                } else {
                    print!(" advice_cpu=not_compared");
                }
            } else {
                print!(" advice_inputs=not_recorded");
            }
        }
    }
    if let Some(wait) = admission_wait {
        let (label, free) = match wait.reason {
            AdmissionWaitReason::BelowFloor { free_bytes } => ("below_floor", Some(free_bytes)),
            AdmissionWaitReason::Unknown => ("unknown", None),
        };
        print!(
            " admission_wait={label} path={:?} floor_bytes={} checked_at_ms={}",
            wait.path, wait.floor_bytes, wait.checked_at_ms
        );
        if let Some(free) = free {
            print!(" free_bytes={free}");
        }
    }
    if let Some(wait) = overlap_wait {
        print!(
            " overlap_wait={} overlap_checked_at_ms={} overlap_retry={}",
            wait.reason.label(),
            wait.checked_at_ms,
            wait.reason.retry()
        );
    }
    if let Some(at) = critical_pressure_checked_at_ms {
        print!(" first_grant_wait=critical_pressure pressure_checked_at_ms={at}");
    }
    if let Some(Recovery::Released(release)) = &recovery {
        print!(" {}", describe_release(release));
    }
    print!(" owner={}", Owner::label(owner.as_ref(), id, &status));
    println!();
    if matches!(status, Status::Exited { .. }) {
        match audit.and_then(|audit| audit.observed_memory) {
            Some(ObservedMemory::DarwinWait4LeaderMaxRss { bytes }) => println!(
                "observed memory: Darwin wait4 peak RSS {bytes} B (leader and waited descendants)"
            ),
            None => println!("observed memory: unavailable"),
        }
    }
    if let Some(Recovery::Offer(offer)) = recovery {
        if audit.is_some_and(|audit| audit.started_ms.is_some()) {
            println!(
                "The coordinator observed this build start. Its completion is unknown and its slot is held."
            );
        } else {
            println!(
                "The coordinator granted this build a slot. Whether it launched or stopped is unknown."
            );
        }
        println!("Developer confirmation: I verified this build stopped. Release its slot.");
        println!(
            "A mistaken confirmation can overlap builds. Confirm only if the original build cannot start or continue."
        );
        println!("chill release {id} {offer}");
    }
    Ok(())
}

fn admission_preview(preview: AdmissionPreview) {
    let verdict = match preview.verdict {
        PreviewVerdict::NotApplicable => "not-applicable",
        PreviewVerdict::Defer => "defer",
        PreviewVerdict::InsufficientEvidence => "insufficient-evidence",
    };
    let pressure = preview.pressure.label();
    let paging = match preview.paging {
        Paging::Unavailable => "unavailable",
        Paging::NoBaseline => "no-baseline",
        Paging::Stale => "stale",
        Paging::Rollback => "rollback",
        Paging::Observed { .. } => "observed",
    };
    let workload = match preview.workload_memory {
        WorkloadMemory::Unknown => "unknown",
    };
    print!(" preview={verdict} pressure={pressure} paging={paging} workload_memory={workload}");
    if let Some(sample_mono_us) = preview.sample_mono_us {
        print!(" sample_mono_us={sample_mono_us}");
    }
    if let Paging::Observed {
        window_start_mono_us,
        window_us,
        swap_in_pages,
        swap_out_pages,
    } = preview.paging
    {
        print!(
            " paging_start_mono_us={window_start_mono_us} paging_window_us={window_us} swap_in_pages={swap_in_pages} swap_out_pages={swap_out_pages}"
        );
    }
}

pub(super) fn recent(jobs: Vec<RecentJob>, now: u64) {
    for job in jobs {
        let description = match job.status {
            RecentStatus::Job(_) if job.saving_result => "saving-result".into(),
            RecentStatus::Job(status) => describe(&status),
            RecentStatus::Exited {
                outcome,
                cancel_requested,
            } => format!(
                "{}{}",
                describe_outcome(outcome),
                describe_term(cancel_requested)
            ),
        };
        print!("{} {description}", job.id);
        if job.slot_released {
            print!(" (slot released)");
        } else if matches!(
            job.status,
            RecentStatus::Job(Status::LaunchUnknown | Status::CannotVerify)
        ) {
            print!(" (slot held)");
        }
        if let Some(audit) = job.audit {
            let reason = if audit.slot_occupied {
                "slot-occupied"
            } else {
                "slot-available"
            };
            let (label, end) = if matches!(job.status, RecentStatus::Job(Status::Queued)) {
                ("waiting_ms", Some(now))
            } else {
                ("wait_ms", audit.granted_ms.or(audit.finished_ms))
            };
            let elapsed = end.and_then(|end| end.checked_sub(audit.submitted_ms));
            let elapsed = elapsed.map_or_else(|| "unknown".into(), |ms| ms.to_string());
            print!(" reason={reason} {label}={elapsed}");
            for (label, timestamp) in [
                ("started_ms", audit.started_ms),
                ("finished_ms", audit.finished_ms),
            ] {
                if let Some(timestamp) = timestamp {
                    print!(" {label}={timestamp}");
                }
            }
        } else {
            print!(" reason=unknown wait_ms=unknown");
        }
        println!();
        if let Some(history) = job.workload_history {
            workload_history(history);
        }
    }
}

fn workload_history(history: WorkloadHistory) {
    let WorkloadHistory {
        exited_zero,
        failed,
        aborted,
        term_accepted,
        rss_samples,
        wall_samples,
        peak_wait4_rss_bytes,
        max_recorded_wall_ms,
        latest_recorded_wall_ms,
    } = history;
    let total = u16::from(exited_zero) + u16::from(failed) + u16::from(aborted);
    if total == 0 {
        println!(
            "  workload history unknown (no matching retained receipts); admission_effect=none"
        );
        return;
    }

    let measurement = |sample: Option<HistoryMeasurement>, unit: &str| {
        sample.map_or_else(
            || "unknown".into(),
            |HistoryMeasurement { value, lower_bound }| {
                let bound = if lower_bound { " (lower bound)" } else { "" };
                format!("{value} {unit}{bound}")
            },
        )
    };
    println!(
        "  workload history exact invocation: {total} receipts ({exited_zero} exited zero, {failed} failed, {aborted} signalled; TERM accepted on {term_accepted}); wait4 peak RSS {} ({rss_samples}/{total} samples; leader and waited descendants); recorded wall max {} latest {} ({wall_samples}/{total} samples); missing=tree-peak,io,disk-high-water,warm-cold,class-prior; admission_effect=none",
        measurement(peak_wait4_rss_bytes, "bytes"),
        measurement(max_recorded_wall_ms, "ms"),
        measurement(latest_recorded_wall_ms, "ms"),
    );
}

pub(super) fn describe_release(release: &Release) -> String {
    let origin = match release.origin {
        ReleaseOrigin::VerifiedReboot => "verified-reboot".to_owned(),
        ReleaseOrigin::Operator { peer_uid, .. } => format!("operator peer_uid={peer_uid}"),
    };
    format!(
        "slot-released origin={origin} released_ms={}",
        release.released_ms
    )
}

pub(super) fn describe(status: &Status) -> String {
    match status {
        Status::Queued => "queued".into(),
        Status::Cancelled => "cancelled".into(),
        Status::OwnerDeparted => "owner_departed (caller exited before launch grant)".into(),
        Status::OwnerUnverified(errno) => format!(
            "owner_unverified (withdrawn before launch: {})",
            io::Error::from_raw_os_error(*errno)
        ),
        Status::CancellationPending => {
            "cancellation-pending (this job will not launch; retry cancellation)".into()
        }
        Status::AcceptanceUnknown => {
            "acceptance-unknown (submission could not be confirmed; this job will not launch)"
                .into()
        }
        Status::Running { pid } => format!("running pid={pid}"),
        Status::Cancelling { pid, signalled } => format!(
            "cancelling pid={pid} cancel_requested=term {}",
            if *signalled {
                "signalled"
            } else {
                "no-signalable-member"
            }
        ),
        Status::SignalUnavailable {
            pid,
            cancel_requested,
        } => format!(
            "signal_unavailable pid={pid}{} (slot held)",
            describe_term(*cancel_requested)
        ),
        Status::LaunchUnknown => "launch-unknown".into(),
        Status::OwnerPending => "owner-pending".into(),
        Status::CannotVerify => "cannot_verify".into(),
        Status::Exited {
            outcome,
            retained,
            capture,
            cancel_requested,
        } => {
            let result = describe_outcome(*outcome);
            let mut result = match (retained, capture) {
                (false, _) => format!("{result} output-expired"),
                (true, Capture::Truncated) => format!("{result} output-truncated"),
                (true, Capture::Incomplete) => format!("{result} output-incomplete"),
                (true, Capture::Complete) => result,
            };
            result.push_str(describe_term(*cancel_requested));
            result
        }
        Status::SpawnFailed(errno) => {
            format!("spawn-failed ({})", io::Error::from_raw_os_error(*errno))
        }
        Status::Abandoned => "abandoned (daemon stopped before launch)".into(),
    }
}

fn describe_outcome(outcome: Outcome) -> String {
    match outcome {
        Outcome::Exit(code) => format!("exited code={code}"),
        Outcome::Signal(signal) => format!("signaled signal={signal}"),
    }
}

fn describe_term(attempt: Option<TermAttempt>) -> &'static str {
    match attempt {
        None => "",
        Some(TermAttempt::Unknown) => " cancel_requested=term acceptance-unknown",
        Some(TermAttempt::Accepted) => " cancel_requested=term signalled",
        Some(TermAttempt::NoSignalableMember) => " cancel_requested=term no-signalable-member",
        Some(TermAttempt::Unavailable) => " cancel_requested=term unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exited(retained: bool, capture: Capture, cancel_requested: Option<TermAttempt>) -> String {
        describe(&Status::Exited {
            outcome: Outcome::Exit(3),
            retained,
            capture,
            cancel_requested,
        })
    }

    #[test]
    fn describe_keeps_proof_matched_status_prefixes() {
        assert_eq!(describe(&Status::Running { pid: 42 }), "running pid=42");
        assert_eq!(describe(&Status::LaunchUnknown), "launch-unknown");
        assert_eq!(describe(&Status::CannotVerify), "cannot_verify");
        assert_eq!(
            describe(&Status::Abandoned),
            "abandoned (daemon stopped before launch)"
        );
        assert_eq!(
            describe(&Status::CancellationPending),
            "cancellation-pending (this job will not launch; retry cancellation)"
        );
    }

    #[test]
    fn describe_cancelling_distinguishes_signal_delivery() {
        assert_eq!(
            describe(&Status::Cancelling {
                pid: 7,
                signalled: true
            }),
            "cancelling pid=7 cancel_requested=term signalled"
        );
        assert_eq!(
            describe(&Status::Cancelling {
                pid: 7,
                signalled: false
            }),
            "cancelling pid=7 cancel_requested=term no-signalable-member"
        );
        assert_eq!(
            describe(&Status::SignalUnavailable {
                pid: 7,
                cancel_requested: Some(TermAttempt::Unavailable)
            }),
            "signal_unavailable pid=7 cancel_requested=term unavailable (slot held)"
        );
    }

    #[test]
    fn describe_exited_reports_output_retention_then_term() {
        assert_eq!(exited(true, Capture::Complete, None), "exited code=3");
        assert_eq!(
            exited(true, Capture::Truncated, None),
            "exited code=3 output-truncated"
        );
        assert_eq!(
            exited(true, Capture::Incomplete, None),
            "exited code=3 output-incomplete"
        );
        // Expiry wins over capture state: the bytes are gone either way.
        assert_eq!(
            exited(false, Capture::Truncated, Some(TermAttempt::Accepted)),
            "exited code=3 output-expired cancel_requested=term signalled"
        );
    }

    #[test]
    fn describe_outcome_and_term_cover_every_variant() {
        assert_eq!(describe_outcome(Outcome::Exit(0)), "exited code=0");
        assert_eq!(describe_outcome(Outcome::Signal(15)), "signaled signal=15");
        assert_eq!(describe_term(None), "");
        assert_eq!(
            describe_term(Some(TermAttempt::Unknown)),
            " cancel_requested=term acceptance-unknown"
        );
        assert_eq!(
            describe_term(Some(TermAttempt::NoSignalableMember)),
            " cancel_requested=term no-signalable-member"
        );
    }

    #[test]
    fn describe_release_names_origin_without_offer() {
        let reboot = Release {
            origin: ReleaseOrigin::VerifiedReboot,
            released_ms: 10,
        };
        assert_eq!(
            describe_release(&reboot),
            "slot-released origin=verified-reboot released_ms=10"
        );
        let operator = Release {
            origin: ReleaseOrigin::Operator {
                offer: "secret-offer".into(),
                peer_uid: 501,
            },
            released_ms: 20,
        };
        assert_eq!(
            describe_release(&operator),
            "slot-released origin=operator peer_uid=501 released_ms=20"
        );
    }
}
