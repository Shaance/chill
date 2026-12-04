use std::{
    collections::VecDeque,
    io::{self, Write},
};

use crate::{
    protocol::{HistoryMeasurement, ObservedMemory, Outcome, Phase, TermAttempt, WorkloadHistory},
    storage::{Record, Storage},
};

const RETAINED_RESULTS: usize = 16;

#[derive(Default)]
pub struct History {
    retained: VecDeque<(u64, String)>,
}

impl History {
    pub fn newest_first(&self) -> impl Iterator<Item = &str> {
        self.retained.iter().rev().map(|(_, id)| id.as_str())
    }

    pub fn restore(&mut self, storage: &Storage, id: String, finished: u64) {
        self.record(id, finished);
        self.retained.make_contiguous().sort_unstable();
        self.trim(storage);
    }

    pub fn remember(&mut self, storage: &Storage, id: String, finished: u64) {
        self.record(id, finished);
        self.trim(storage);
    }

    fn record(&mut self, id: String, finished: u64) {
        // A provisional boot-released row can later receive its exact owner result.
        self.retained.retain(|(_, existing)| existing != &id);
        self.retained.push_back((finished, id));
    }

    fn trim(&mut self, storage: &Storage) {
        if self.retained.len() <= RETAINED_RESULTS {
            return;
        }
        let (_, oldest) = self
            .retained
            .pop_front()
            .expect("retention has an oldest job");
        let expire = storage.prune_output(&oldest).and_then(|()| {
            if let Some(mut record) = storage.read(&oldest)? {
                record.audit = None;
                storage.write(&oldest, &record)?;
                // A late reservation will now see the expired row. A failed
                // unlink can be retried from the name during ordinary replay.
                storage.prune_helper_observation(&oldest, record.nonce);
            }
            Ok(())
        });
        if let Err(error) = expire {
            let _ = writeln!(
                io::stderr().lock(),
                "chill: could not prune job {oldest} history: {error}"
            );
        }
    }
}

impl WorkloadHistory {
    // Callers traverse retained settlements newest first. Only exact owner
    // outcomes contribute, including ones whose output capture was truncated.
    pub fn observe(&mut self, record: &Record) {
        let (
            Some(_),
            Phase::Exited {
                outcome,
                cancel_requested,
                ..
            },
            Some(audit),
        ) = (record.nonce, record.phase, record.audit)
        else {
            return;
        };
        let accepted = matches!(cancel_requested, Some(TermAttempt::Accepted));
        if accepted {
            self.term_accepted += 1;
        }
        match outcome {
            Outcome::Exit(0) => self.exited_zero += 1,
            Outcome::Exit(_) => self.failed += 1,
            Outcome::Signal(_) => self.aborted += 1,
        }
        let lower_bound = accepted || !matches!(outcome, Outcome::Exit(0));
        if let Some(ObservedMemory::DarwinWait4LeaderMaxRss { bytes }) = audit.observed_memory {
            self.rss_samples += 1;
            keep_max(
                &mut self.peak_wait4_rss_bytes,
                HistoryMeasurement {
                    value: bytes.get(),
                    lower_bound,
                },
            );
        }
        if let Some(value) = audit
            .started_ms
            .filter(|start| *start != 0)
            .zip(audit.finished_ms)
            .and_then(|(start, finish)| finish.checked_sub(start))
        {
            self.wall_samples += 1;
            let sample = HistoryMeasurement { value, lower_bound };
            self.latest_recorded_wall_ms.get_or_insert(sample);
            keep_max(&mut self.max_recorded_wall_ms, sample);
        }
    }
}

fn keep_max(maximum: &mut Option<HistoryMeasurement>, sample: HistoryMeasurement) {
    if maximum.is_none_or(|current| {
        sample.value > current.value
            || (sample.value == current.value && !sample.lower_bound && current.lower_bound)
    }) {
        *maximum = Some(sample);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Audit;
    use std::{num::NonZeroU64, os::unix::fs::PermissionsExt};

    fn executed(outcome: Outcome, started: u64, finished: u64, peak: Option<u64>) -> Record {
        Record {
            fingerprint: "fixture".into(),
            owner: None,
            phase: Phase::Exited {
                outcome,
                truncated: true,
                incomplete: false,
                cancel_requested: None,
            },
            audit: Some(Audit {
                slot_occupied: false,
                submitted_ms: 1,
                granted_ms: Some(2),
                started_ms: Some(started),
                finished_ms: Some(finished),
                admission_preview: None,
                observed_memory: peak.map(|value| ObservedMemory::DarwinWait4LeaderMaxRss {
                    bytes: NonZeroU64::new(value).unwrap(),
                }),
                second_slot_advice: None,
            }),
            boot: None,
            release: None,
            release_boot: None,
            nonce: Some([1; 16]),
            paired_grant: None,
        }
    }

    #[test]
    fn workload_history_counts_only_executed_attempts_and_keeps_unknown_samples() {
        let mut history = WorkloadHistory::default();
        let mut record = executed(Outcome::Exit(0), 30, 20, None);
        record.nonce = None;
        history.observe(&record);
        record.nonce = Some([2; 16]);
        record.phase = Phase::SpawnFailed(libc::ENOENT);
        history.observe(&record);
        assert_eq!(
            (history.exited_zero, history.failed, history.aborted),
            (0, 0, 0)
        );
        record.phase = executed(Outcome::Exit(0), 30, 20, None).phase;
        history.observe(&record);
        assert_eq!(history.exited_zero, 1);
        assert_eq!((history.rss_samples, history.wall_samples), (0, 0));
        assert!(history.peak_wait4_rss_bytes.is_none());
        assert!(history.max_recorded_wall_ms.is_none());
        assert!(history.latest_recorded_wall_ms.is_none());
    }

    #[test]
    fn workload_history_uses_peak_and_keeps_the_winning_outcomes_bound() {
        let mut history = WorkloadHistory::default();
        history.observe(&executed(Outcome::Signal(15), 300, 310, Some(150)));
        history.observe(&executed(Outcome::Exit(9), 100, 120, None));
        history.observe(&executed(Outcome::Exit(0), 10, 40, Some(100)));
        assert_eq!(
            (history.exited_zero, history.failed, history.aborted),
            (1, 1, 1)
        );
        assert_eq!((history.rss_samples, history.wall_samples), (2, 3));
        let peak = history.peak_wait4_rss_bytes.unwrap();
        assert_eq!(peak.value, 150);
        assert!(peak.lower_bound);
        let longest = history.max_recorded_wall_ms.unwrap();
        assert_eq!(longest.value, 30);
        assert!(!longest.lower_bound);
        let newest = history.latest_recorded_wall_ms.unwrap();
        assert_eq!(newest.value, 10);
        assert!(newest.lower_bound);

        history.observe(&executed(Outcome::Exit(0), 2, 3, Some(150)));
        assert!(!history.peak_wait4_rss_bytes.unwrap().lower_bound);
    }

    #[test]
    fn repeated_settlement_replaces_the_original_history_entry() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let mut history = History::default();
        history.restore(&storage, "a".into(), 2);
        history.remember(&storage, "b".into(), 3);
        history.restore(&storage, "a".into(), 4);
        assert_eq!(history.newest_first().collect::<Vec<_>>(), ["a", "b"]);
        history.remember(&storage, "b".into(), 5);
        assert_eq!(history.newest_first().collect::<Vec<_>>(), ["b", "a"]);
    }

    #[test]
    fn accepted_term_makes_a_zero_exit_sample_a_lower_bound() {
        for (attempt, delivered) in [
            (TermAttempt::Accepted, true),
            (TermAttempt::NoSignalableMember, false),
            (TermAttempt::Unavailable, false),
        ] {
            let mut record = executed(Outcome::Exit(0), 10, 40, Some(125));
            if let Phase::Exited {
                cancel_requested, ..
            } = &mut record.phase
            {
                *cancel_requested = Some(attempt);
            }
            let mut history = WorkloadHistory::default();
            history.observe(&record);
            assert_eq!(history.exited_zero, 1);
            assert_eq!(history.term_accepted, u8::from(delivered));
            assert_eq!(history.peak_wait4_rss_bytes.unwrap().lower_bound, delivered);
            assert_eq!(history.max_recorded_wall_ms.unwrap().lower_bound, delivered);
            assert_eq!(
                history.latest_recorded_wall_ms.unwrap().lower_bound,
                delivered
            );
        }
    }
}
