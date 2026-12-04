use crate::{
    host_memory::{
        ClockStamp, Level, Sample,
        paging::{Gap, PagingTracker, Window},
    },
    protocol::{AdmissionPreview, Paging, Pressure, PreviewVerdict, WorkloadMemory},
};

pub struct Sampler {
    origin_us: Option<u64>,
    paging: PagingTracker,
}

impl Sampler {
    pub fn new(origin_us: Option<u64>) -> Self {
        Self {
            origin_us,
            paging: PagingTracker::default(),
        }
    }

    // The actor installs this next sampler only after the queued record is durable.
    pub fn preview(&self, slot_occupied: bool, sample: Sample) -> (Self, AdmissionPreview) {
        let clock = sample.clock.ok();
        let pressure = match clock.and(sample.level) {
            Some(Level::Normal) => Pressure::Normal,
            Some(Level::Warning) => Pressure::Warning,
            Some(Level::Critical) => Pressure::Critical,
            None => Pressure::Unavailable,
        };
        let mut next = self.paging;
        let paging = self.advisory_paging(next.observe(sample));
        let preview = AdmissionPreview {
            pressure,
            paging,
            verdict: verdict(slot_occupied, pressure, paging),
            workload_memory: WorkloadMemory::Unknown,
            sample_mono_us: clock.and_then(|stamp| self.relative_us(stamp)),
        };
        (
            Self {
                origin_us: self.origin_us,
                paging: next,
            },
            preview,
        )
    }

    fn relative_us(&self, stamp: ClockStamp) -> Option<u64> {
        stamp.mono_us()?.checked_sub(self.origin_us?)
    }

    fn advisory_paging(&self, observation: Result<Window, Gap>) -> Paging {
        match observation {
            Ok(window) => match self.relative_us(window.start) {
                Some(window_start_mono_us) => Paging::Observed {
                    window_start_mono_us,
                    window_us: window.interval_us,
                    swap_in_pages: window.swap_in_pages,
                    swap_out_pages: window.swap_out_pages,
                },
                None => Paging::Unavailable,
            },
            Err(Gap::FirstSample) => Paging::NoBaseline,
            Err(Gap::InterSampleSuspended | Gap::StaleInterval) => Paging::Stale,
            Err(Gap::ClockRollbackOrDuplicate | Gap::CounterRollback) => Paging::Rollback,
            Err(
                Gap::MissingClock
                | Gap::CaptureSuspended
                | Gap::CaptureTooLong
                | Gap::MissingCounters
                | Gap::PageSizeChanged,
            ) => Paging::Unavailable,
        }
    }
}

fn verdict(slot_occupied: bool, pressure: Pressure, paging: Paging) -> PreviewVerdict {
    if !slot_occupied {
        PreviewVerdict::NotApplicable
    } else if matches!(pressure, Pressure::Warning | Pressure::Critical)
        || matches!(paging, Paging::Observed { swap_out_pages, .. } if swap_out_pages > 0)
    {
        PreviewVerdict::Defer
    } else {
        PreviewVerdict::InsufficientEvidence
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_memory::{CaptureError, SwapCounters};

    #[test]
    fn legacy_audit_and_reopened_preview_keep_their_original_evidence() {
        use crate::{
            protocol::{Audit, Phase},
            storage::{Record, Storage},
        };
        use std::{fs, os::unix::fs::PermissionsExt};

        let legacy = serde_json::json!({
            "slot_occupied": false,
            "submitted_ms": 5,
            "granted_ms": null,
            "started_ms": null,
            "finished_ms": 7,
        });
        let mut audit: Audit = serde_json::from_value(legacy.clone()).unwrap();
        assert!(audit.admission_preview.is_none());
        assert_eq!(serde_json::to_value(audit).unwrap(), legacy);

        let retained = serde_json::json!({
            "pressure": "normal",
            "paging": {
                "state": "observed",
                "window_start_mono_us": 15,
                "window_us": 5,
                "swap_in_pages": 1,
                "swap_out_pages": 0,
            },
            "verdict": "insufficient_evidence",
            "workload_memory": "unknown",
            "sample_mono_us": 20,
        });
        audit.slot_occupied = true;
        audit.admission_preview = Some(serde_json::from_value(retained.clone()).unwrap());
        let record = Record {
            fingerprint: String::new(),
            owner: None,
            phase: Phase::Cancelled,
            audit: Some(audit),
            boot: None,
            release: None,
            release_boot: None,
            nonce: None,
            paired_grant: None,
        };
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let id = "a".repeat(32);
        Storage::lock(root.path())
            .unwrap()
            .write(&id, &record)
            .unwrap();
        let reopened = Storage::lock(root.path())
            .unwrap()
            .read(&id)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(reopened.audit.unwrap().admission_preview).unwrap(),
            retained
        );

        let (_, preview) = Sampler::new(Some(0)).preview(true, sample(10, 0));
        assert_eq!(preview.paging, Paging::NoBaseline);
    }

    fn sample(mono_us: u64, out_pages: u64) -> Sample {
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

    #[test]
    fn paging_rejects_missing_stale_and_rolled_back_counters() {
        let (sampler, _) = Sampler::new(Some(250_000)).preview(true, sample(1_000_000, 100));
        let (_, exact_limit) = sampler.preview(true, sample(13_000_000, 101));
        assert_eq!(
            exact_limit.paging,
            Paging::Observed {
                window_start_mono_us: 750_000,
                window_us: 12_000_000,
                swap_in_pages: 0,
                swap_out_pages: 1,
            }
        );
        assert_eq!(exact_limit.sample_mono_us, Some(12_750_000));

        let (_, stale) = sampler.preview(true, sample(13_000_001, 101));
        assert_eq!(stale.paging, Paging::Stale);
        assert_eq!(stale.verdict, PreviewVerdict::InsufficientEvidence);

        let mut missing = sample(5_000_000, 101);
        missing.swap = None;
        let (_, quiet_level) = sampler.preview(true, missing);
        assert_eq!(quiet_level.pressure, Pressure::Normal);
        assert_eq!(quiet_level.paging, Paging::Unavailable);
        assert_eq!(quiet_level.verdict, PreviewVerdict::InsufficientEvidence);
        missing.level = Some(Level::Warning);
        let (_, warning_level) = sampler.preview(true, missing);
        assert_eq!(warning_level.pressure, Pressure::Warning);
        assert_eq!(warning_level.paging, Paging::Unavailable);
        assert_eq!(warning_level.verdict, PreviewVerdict::Defer);

        let mut split = sample(5_000_000, 101);
        split.level = Some(Level::Warning);
        split.clock = Err(CaptureError::Suspended);
        let (_, rejected) = sampler.preview(true, split);
        assert_eq!(rejected.pressure, Pressure::Unavailable);
        assert_eq!(rejected.paging, Paging::Unavailable);
        assert_eq!(rejected.verdict, PreviewVerdict::InsufficientEvidence);

        let (_, rollback) = sampler.preview(true, sample(5_000_000, 80));
        assert_eq!(rollback.paging, Paging::Rollback);
        assert_eq!(rollback.verdict, PreviewVerdict::InsufficientEvidence);
    }

    #[test]
    fn preview_only_defers_contended_work_with_observed_adverse_evidence() {
        let observed = |swap_out_pages| Paging::Observed {
            window_start_mono_us: 0,
            window_us: 1,
            swap_in_pages: 64,
            swap_out_pages,
        };
        assert_eq!(
            verdict(false, Pressure::Warning, observed(1)),
            PreviewVerdict::NotApplicable
        );
        assert_eq!(
            verdict(true, Pressure::Warning, Paging::Unavailable),
            PreviewVerdict::Defer
        );
        assert_eq!(
            verdict(true, Pressure::Unavailable, observed(1)),
            PreviewVerdict::Defer
        );
        assert_eq!(
            verdict(true, Pressure::Normal, observed(0)),
            PreviewVerdict::InsufficientEvidence
        );
        assert_eq!(
            verdict(true, Pressure::Unavailable, Paging::Stale),
            PreviewVerdict::InsufficientEvidence
        );
    }
}
