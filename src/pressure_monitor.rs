use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::host_memory::{CaptureError, ClockStamp, Level, Sample, SwapCounters};

pub mod incident;

pub const INTERVAL_MS: u64 = 4_000;
pub const MAX_WINDOW_US: u64 = 12_000_000;
pub const ACTIVE_BYTES_PER_SEC: u64 = 1_048_576;
const ENTRY_SAMPLES: usize = 4;
const ACTIVE_WINDOWS: usize = 2;
const RECOVERY_SAMPLES: usize = 5;
const UNKNOWN_SAMPLES: u8 = 3;
const EVENT_LIMIT: usize = 64;
const DRY_REASON: &str = "empty_queue_in_open_pressure_episode";
const NO_OWNER: &str = "not_consulted";

#[derive(Deserialize, Serialize)]
struct DevelopmentDefaults {
    interval_ms: u64,
    maximum_window_us: u64,
    active_bytes_per_second: u64,
    entry_samples: usize,
    active_windows: usize,
    recovery_samples: usize,
}

const DEVELOPMENT_DEFAULTS: DevelopmentDefaults = DevelopmentDefaults {
    interval_ms: INTERVAL_MS,
    maximum_window_us: MAX_WINDOW_US,
    active_bytes_per_second: ACTIVE_BYTES_PER_SEC,
    entry_samples: ENTRY_SAMPLES,
    active_windows: ACTIVE_WINDOWS,
    recovery_samples: RECOVERY_SAMPLES,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Gap {
    FirstSample,
    MissingClock,
    CaptureSuspended,
    CaptureTooLong,
    InterSampleSuspended,
    MissingCounters,
    ClockRollbackOrDuplicate,
    PageSizeChanged,
    CounterRollback,
    #[serde(rename = "gap")]
    StaleInterval,
}

impl From<CaptureError> for Gap {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::MissingClock => Self::MissingClock,
            CaptureError::ClockRollback => Self::ClockRollbackOrDuplicate,
            CaptureError::Suspended => Self::CaptureSuspended,
            CaptureError::TooLong => Self::CaptureTooLong,
        }
    }
}

// Only a ready sample can contribute to a rate. A quarantined sample is
// the last trusted floor, retained across missing and regressed observations.
#[derive(Clone, Copy)]
enum Baseline {
    Ready(Sample),
    Quarantined(Sample),
}

struct SamplePair {
    start: ClockStamp,
    end: ClockStamp,
    old: SwapCounters,
    new: SwapCounters,
}

impl SamplePair {
    fn checked(previous: Sample, current: Sample) -> Result<Self, Gap> {
        let start = previous.clock?;
        let end = current.clock?;
        end.require_newer_than(start)?;
        let (old, new) = previous
            .swap
            .zip(current.swap)
            .ok_or(Gap::MissingCounters)?;
        if old.page_bytes != new.page_bytes {
            return Err(Gap::PageSizeChanged);
        }
        if new.in_pages < old.in_pages || new.out_pages < old.out_pages {
            return Err(Gap::CounterRollback);
        }
        Ok(Self {
            start,
            end,
            old,
            new,
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Paging {
    Unknown {
        reason: Gap,
    },
    Observed {
        interval_us: u64,
        page_bytes: u32,
        swap_in_pages: u64,
        swap_out_pages: u64,
        swap_in_bytes_per_sec: f64,
        swap_out_bytes_per_sec: f64,
    },
}

impl Paging {
    fn between(
        SamplePair {
            start,
            end,
            old,
            new,
        }: SamplePair,
    ) -> Result<Self, Gap> {
        let interval_ns = end.elapsed_ns_since(start).map_err(|error| match error {
            CaptureError::Suspended => Gap::InterSampleSuspended,
            other => other.into(),
        })?;
        if interval_ns > u128::from(MAX_WINDOW_US) * 1_000 {
            return Err(Gap::StaleInterval);
        }
        let interval_us = (interval_ns / 1_000) as u64;
        let swap_in_pages = new.in_pages - old.in_pages;
        let swap_out_pages = new.out_pages - old.out_pages;
        let bytes_per_sec =
            |pages| pages as f64 * f64::from(new.page_bytes) * 1_000_000.0 / interval_us as f64;
        Ok(Self::Observed {
            interval_us,
            page_bytes: new.page_bytes,
            swap_in_pages,
            swap_out_pages,
            swap_in_bytes_per_sec: bytes_per_sec(swap_in_pages),
            swap_out_bytes_per_sec: bytes_per_sec(swap_out_pages),
        })
    }

    fn active(self) -> bool {
        self.active_at(ACTIVE_BYTES_PER_SEC)
    }

    fn active_at(self, threshold: u64) -> bool {
        matches!(
            self,
            Self::Observed { swap_in_pages, swap_out_pages, page_bytes, interval_us, .. }
                if u128::from(swap_in_pages.max(swap_out_pages)) * u128::from(page_bytes) * 1_000_000
                    >= u128::from(threshold) * u128::from(interval_us)
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Observation {
    sampled_unix_ms: u64,
    mono_us: Option<u64>,
    level: Option<Level>,
    paging: Paging,
}

impl Observation {
    fn comparable(self) -> bool {
        self.level.is_some() && matches!(self.paging, Paging::Observed { .. })
    }

    fn normal(self) -> bool {
        self.level == Some(Level::Normal)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ObservedState {
    Unknown,
    Healthy,
    Watching,
    Episode,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct QueueCounts {
    pub held: usize,
    pub queued: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum FollowUp {
    Pending,
    Observed { observation: Observation },
    Restarted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct UnknownFollowUps {
    first: Observation,
    last: Observation,
    count: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Event {
    Started {
        previous_report_ignored: bool,
    },
    EvidenceUnknown {
        observation: Observation,
    },
    EvidenceRestored {
        observation: Observation,
    },
    EpisodeOpened {
        episode: u64,
        evidence: [Observation; ENTRY_SAMPLES],
    },
    DryDecision {
        episode: u64,
        reason: String,
        entry_confirmed: Observation,
        decision_sample: Observation,
        queue: QueueCounts,
        owner_eligibility: String,
        action: Option<String>,
        ran: bool,
        next_target_mono_us: Option<u64>,
        next_comparable: FollowUp,
        unknown_follow_ups: Option<UnknownFollowUps>,
    },
    EpisodeClosed {
        episode: u64,
        evidence: [Observation; RECOVERY_SAMPLES],
        decision_recorded: bool,
    },
}

#[derive(Deserialize, Serialize)]
struct RetainedEvent {
    epoch: String,
    epoch_unix_ms: u64,
    event: Event,
}

impl RetainedEvent {
    fn valid_shape(&self) -> bool {
        if self.epoch.len() != 32
            || !self
                .epoch
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return false;
        }
        match &self.event {
            Event::DryDecision {
                reason,
                queue,
                owner_eligibility,
                action,
                ran,
                ..
            } => {
                reason == DRY_REASON
                    && owner_eligibility == NO_OWNER
                    && action.is_none()
                    && !ran
                    && queue.held == 0
                    && queue.queued == 0
            }
            _ => true,
        }
    }
}

struct Episode {
    id: u64,
    entry_confirmed: Observation,
    decided: bool,
}

pub struct Monitor {
    epoch: String,
    epoch_unix_ms: u64,
    baseline: Option<Baseline>,
    last_observation: Option<Observation>,
    state: ObservedState,
    unknown_streak: u8,
    recent: VecDeque<Observation>,
    episode: Option<Episode>,
    next_episode: u64,
    events: VecDeque<RetainedEvent>,
    pending_follow_up: Option<usize>,
    dirty: bool,
}

impl Monitor {
    pub fn new(epoch: String, epoch_unix_ms: u64, previous_report: Option<&[u8]>) -> Self {
        #[derive(Deserialize)]
        struct Retained {
            schema_version: u32,
            events: VecDeque<RetainedEvent>,
        }

        let previous = previous_report
            .and_then(|bytes| serde_json::from_slice::<Retained>(bytes).ok())
            .filter(|report| {
                report.schema_version == 1 && report.events.iter().all(RetainedEvent::valid_shape)
            });
        let previous_report_ignored = previous_report.is_some() && previous.is_none();
        let mut events = previous.map_or_else(VecDeque::new, |report| report.events);
        while events.len() >= EVENT_LIMIT {
            events.pop_front();
        }
        for item in &mut events {
            if let Event::DryDecision {
                next_comparable, ..
            } = &mut item.event
                && matches!(next_comparable, FollowUp::Pending)
            {
                *next_comparable = FollowUp::Restarted;
            }
        }
        let mut monitor = Self {
            epoch,
            epoch_unix_ms,
            baseline: None,
            last_observation: None,
            state: ObservedState::Unknown,
            unknown_streak: 0,
            recent: VecDeque::with_capacity(RECOVERY_SAMPLES),
            episode: None,
            next_episode: 1,
            events,
            pending_follow_up: None,
            dirty: false,
        };
        monitor.record(Event::Started {
            previous_report_ignored,
        });
        monitor
    }

    fn measure_paging(&mut self, sample: Sample) -> Result<Paging, Gap> {
        let Some(baseline) = self.baseline else {
            sample.clock?;
            sample.swap.ok_or(Gap::MissingCounters)?;
            self.baseline = Some(Baseline::Ready(sample));
            return Err(Gap::FirstSample);
        };
        let (floor, quarantined) = match baseline {
            Baseline::Ready(previous) => (previous, false),
            Baseline::Quarantined(previous) => (previous, true),
        };

        // Check raw order and counters before any duration or sleep decision.
        // A stale interval must not let a regressed reading become the new floor.
        let pair = match SamplePair::checked(floor, sample) {
            Ok(pair) => pair,
            Err(Gap::PageSizeChanged) if !quarantined => {
                self.baseline = Some(Baseline::Ready(sample));
                return Err(Gap::PageSizeChanged);
            }
            Err(reason) => {
                self.baseline = Some(Baseline::Quarantined(floor));
                return Err(reason);
            }
        };
        self.baseline = Some(Baseline::Ready(sample));
        if quarantined {
            return Err(Gap::FirstSample);
        }
        Paging::between(pair)
    }

    pub fn observe(&mut self, sample: Sample, queue: impl FnOnce() -> Option<QueueCounts>) {
        let observation = Observation {
            sampled_unix_ms: sample.sampled_unix_ms,
            mono_us: sample.clock.ok().and_then(ClockStamp::mono_us),
            level: sample.level,
            paging: self
                .measure_paging(sample)
                .unwrap_or_else(|reason| Paging::Unknown { reason }),
        };
        self.last_observation = Some(observation);
        self.record_follow_up(observation);

        if !observation.comparable() {
            self.recent.clear();
            self.unknown_streak = self.unknown_streak.saturating_add(1);
            if self.unknown_streak == UNKNOWN_SAMPLES {
                self.record(Event::EvidenceUnknown { observation });
            }
            self.set_state(ObservedState::Unknown);
            return;
        }
        if self.unknown_streak >= UNKNOWN_SAMPLES {
            self.record(Event::EvidenceRestored { observation });
        }
        self.unknown_streak = 0;
        if self.recent.len() == RECOVERY_SAMPLES {
            self.recent.pop_front();
        }
        self.recent.push_back(observation);

        if let Some(episode) = &self.episode
            && let Some(evidence) = self.recovery()
        {
            self.record(Event::EpisodeClosed {
                episode: episode.id,
                evidence,
                decision_recorded: episode.decided,
            });
            self.episode = None;
        } else if self.episode.is_none()
            && let Some(evidence) = self.entry()
        {
            let id = self.next_episode;
            self.next_episode += 1;
            self.episode = Some(Episode {
                id,
                entry_confirmed: observation,
                decided: false,
            });
            self.record(Event::EpisodeOpened {
                episode: id,
                evidence,
            });
        }

        if let Some(episode) = &mut self.episode {
            if !episode.decided
                && let Some(counts) = queue()
                && counts.held == 0
                && counts.queued == 0
            {
                episode.decided = true;
                let decision = Event::DryDecision {
                    episode: episode.id,
                    reason: DRY_REASON.into(),
                    entry_confirmed: episode.entry_confirmed,
                    decision_sample: observation,
                    queue: counts,
                    owner_eligibility: NO_OWNER.into(),
                    action: None,
                    ran: false,
                    next_target_mono_us: observation
                        .mono_us
                        .and_then(|now| now.checked_add(INTERVAL_MS * 1_000)),
                    next_comparable: FollowUp::Pending,
                    unknown_follow_ups: None,
                };
                self.record(decision);
                self.pending_follow_up = Some(self.events.len() - 1);
            }
            self.set_state(ObservedState::Episode);
        } else if observation.normal() && !observation.paging.active() {
            self.set_state(ObservedState::Healthy);
        } else {
            self.set_state(ObservedState::Watching);
        }
    }

    fn entry(&self) -> Option<[Observation; ENTRY_SAMPLES]> {
        let evidence = self.windows::<ENTRY_SAMPLES>()?;
        (evidence.iter().all(|sample| !sample.normal())
            && evidence[1..]
                .iter()
                .filter(|sample| sample.paging.active())
                .count()
                >= ACTIVE_WINDOWS)
            .then_some(evidence)
    }

    fn recovery(&self) -> Option<[Observation; RECOVERY_SAMPLES]> {
        let evidence = self.windows::<RECOVERY_SAMPLES>()?;
        (evidence.iter().all(|sample| sample.normal())
            && evidence[1..].iter().all(|sample| !sample.paging.active()))
        .then_some(evidence)
    }

    fn windows<const N: usize>(&self) -> Option<[Observation; N]> {
        let start = self.recent.len().checked_sub(N)?;
        Some(std::array::from_fn(|index| self.recent[start + index]))
    }

    fn record_follow_up(&mut self, observation: Observation) {
        let Some(index) = self.pending_follow_up else {
            return;
        };
        let Event::DryDecision {
            next_comparable,
            unknown_follow_ups,
            ..
        } = &mut self.events[index].event
        else {
            unreachable!("a pending follow-up points to its decision")
        };
        if observation.comparable() {
            *next_comparable = FollowUp::Observed { observation };
            self.pending_follow_up = None;
            self.dirty = true;
        } else if let Some(unknown) = unknown_follow_ups {
            unknown.last = observation;
            unknown.count = unknown.count.saturating_add(1);
        } else {
            *unknown_follow_ups = Some(UnknownFollowUps {
                first: observation,
                last: observation,
                count: 1,
            });
            self.dirty = true;
        }
    }

    fn set_state(&mut self, next: ObservedState) {
        self.dirty |= self.state != next;
        self.state = next;
    }

    fn record(&mut self, event: Event) {
        if self.events.len() == EVENT_LIMIT {
            self.events.pop_front();
            self.pending_follow_up = self
                .pending_follow_up
                .and_then(|index| index.checked_sub(1));
        }
        self.events.push_back(RetainedEvent {
            epoch: self.epoch.clone(),
            epoch_unix_ms: self.epoch_unix_ms,
            event,
        });
        self.dirty = true;
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_published(&mut self) {
        self.dirty = false;
    }

    pub fn encode(&self) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "basis": "historical_observation",
            "verified_present_health": false,
            "retained_history_authenticated": false,
            "monitor_epoch": self.epoch,
            "monitor_epoch_unix_ms": self.epoch_unix_ms,
            "observed_state": self.state,
            "last_sample": self.last_observation,
            "open_episode": self.episode.as_ref().map(|episode| episode.id),
            "development_defaults": DEVELOPMENT_DEFAULTS,
            "events": self.events,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn at(second: u64, level: Option<Level>, out_pages: u64) -> Sample {
        Sample {
            level,
            clock: Ok(ClockStamp::from_micros(
                second * 1_000_000,
                second * 1_000_000,
            )),
            sampled_unix_ms: second,
            swap: Some(SwapCounters {
                page_bytes: 16_384,
                in_pages: 0,
                out_pages,
            }),
        }
    }

    fn count(monitor: &Monitor, kind: &str) -> usize {
        let report: serde_json::Value = serde_json::from_slice(&monitor.encode().unwrap()).unwrap();
        report["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event"]["kind"] == kind)
            .count()
    }

    #[test]
    fn incident_reader_preserves_producer_coverage_and_opening_streak() {
        let mut monitor = Monitor::new("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), 0, None);
        let render = |monitor: &Monitor| incident::history(Some(&monitor.encode().unwrap()));
        for second in [0, 4] {
            monitor.observe(at(second, Some(Level::Normal), 0), || None);
        }
        let quiet = render(&monitor);
        assert_eq!(quiet["coverage"]["latest"], "quiet_at_latest_reading");
        assert_eq!(quiet["coverage"]["current_epoch_start_retained"], true);

        monitor.observe(at(20, Some(Level::Normal), 0), || None);
        let gap = render(&monitor);
        assert_eq!(gap["coverage"]["latest"], "unknown");
        assert_eq!(
            gap["coverage"]["latest_observation"]["paging"]["reason"],
            "gap"
        );

        for (second, pages) in [(24, 1024), (28, 2048), (32, 3072), (36, 4096)] {
            monitor.observe(at(second, Some(Level::Warning), pages), || {
                Some(QueueCounts { held: 0, queued: 0 })
            });
        }
        let open = render(&monitor);
        let episode = &open["episodes"][0];
        assert_eq!(episode["status"], "open_in_latest_report");
        assert_eq!(
            episode["opening_evidence"][0]["paging"]["swap_out_pages"],
            1024
        );
        assert_eq!(
            episode["opening_evidence"][3]["paging"]["swap_out_bytes_per_sec"],
            4_194_304.0
        );
        assert_eq!(
            episode["decision"]["queue"],
            serde_json::json!({"held": 0, "queued": 0})
        );
        assert_eq!(episode["decision"]["observer_action"], "none");
        assert_eq!(
            episode["decision"]["next_comparable_after_decision"]["state"],
            "none_yet"
        );

        for second in [40, 44, 48, 52, 56] {
            monitor.observe(at(second, Some(Level::Normal), 4096), || None);
        }
        monitor.observe(at(60, Some(Level::Normal), 4096), || None);
        let closed = render(&monitor);
        let episode = &closed["episodes"][0];
        assert_eq!(episode["status"], "closed_in_history");
        assert_eq!(
            episode["decision"]["next_comparable_after_decision"]["observation"]["mono_us"],
            40_000_000
        );
        assert_eq!(episode["closed"]["mono_us"], 56_000_000);
        assert_eq!(episode["post_close_follow_up"], "not_tracked_by_producer");
        assert_eq!(
            closed["coverage"]["latest_observation"]["mono_us"],
            60_000_000
        );
        assert_eq!(closed["present_pressure"], "unknown");
    }

    #[test]
    fn incident_separates_older_unclosed_history_after_monitor_restart() {
        let mut monitor = Monitor::new("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), 0, None);
        for second in [0, 4, 8, 12, 16] {
            monitor.observe(at(second, Some(Level::Warning), second * 256), || {
                Some(QueueCounts { held: 0, queued: 0 })
            });
        }
        let old = monitor.encode().unwrap();
        let restarted = Monitor::new("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(), 20, Some(&old));
        let view = incident::history(Some(&restarted.encode().unwrap()));
        assert_eq!(view["observer"], "historical");
        assert_eq!(view["coverage"]["latest"], "unknown");
        assert!(view["coverage"]["latest_observation"].is_null());
        let episode = &view["episodes"][0];
        assert_eq!(episode["status"], "ended_without_recorded_closure");
        assert_eq!(
            episode["decision"]["next_comparable_after_decision"]["state"],
            "monitor_restarted"
        );
        assert!(episode.get("post_close_follow_up").is_none());
    }

    #[test]
    fn incident_closed_episode_preserves_decision_recording_after_retention() {
        for evaluated in [false, true] {
            let mut monitor = Monitor::new("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), 0, None);
            for second in [0, 4, 8, 12, 16] {
                monitor.observe(at(second, Some(Level::Warning), second * 256), || {
                    evaluated.then_some(QueueCounts { held: 0, queued: 0 })
                });
            }
            for second in [20, 24, 28, 32, 36] {
                monitor.observe(at(second, Some(Level::Normal), 4096), || None);
            }

            // Retention keeps a suffix. Retain the real closing event alone
            // so the decision (when there was one) and its reason are lost.
            let mut report: serde_json::Value =
                serde_json::from_slice(&monitor.encode().unwrap()).unwrap();
            let closing = report["events"].as_array_mut().unwrap().pop().unwrap();
            assert_eq!(closing["event"]["kind"], "episode_closed");
            assert_eq!(closing["event"]["decision_recorded"], evaluated);
            report["events"] = serde_json::json!([closing]);
            let view = incident::history(Some(&serde_json::to_vec(&report).unwrap()));
            assert_eq!(
                view["episodes"][0]["decision"],
                serde_json::json!({
                    "state": if evaluated { "recorded_details_not_retained" } else { "none_recorded" },
                    "reason": "unknown",
                }),
            );
        }
    }

    #[test]
    fn pressure_decides_once_until_full_recovery() {
        let mut monitor = Monitor::new("epoch-1".into(), 1, None);
        let queries = Cell::new(0);
        let mut sample = |second, level, out_pages| {
            monitor.observe(at(second, level, out_pages), || {
                let n = queries.get();
                queries.set(n + 1);
                match n {
                    0 => Some(QueueCounts { held: 1, queued: 0 }),
                    1 => None,
                    _ => Some(QueueCounts { held: 0, queued: 0 }),
                }
            });
        };

        let normal = Some(Level::Normal);
        let warning = Some(Level::Warning);
        sample(0, normal, 0);
        sample(4, normal, 0);
        sample(8, warning, 1024);
        sample(12, normal, 1024);
        assert_eq!(
            queries.get(),
            0,
            "healthy and brief warnings do not query owners"
        );
        for (second, pages) in [
            (16, 1024),
            (20, 2048),
            (24, 2048),
            (28, 3072),
            (32, 3072),
            (36, 4096),
            (40, 4096),
        ] {
            sample(second, warning, pages);
        }
        assert_eq!(
            queries.get(),
            3,
            "the first verified empty queue makes one decision"
        );
        // A gap, invalid levels, and renewed pressure do not rearm the episode.
        sample(1_240, warning, 8192);
        for second in [1_244, 1_248, 1_252] {
            sample(second, None, 8192);
        }
        for (second, pages) in [(1_256, 8192), (1_260, 9216), (1_264, 9216), (1_268, 10240)] {
            sample(second, warning, pages);
        }
        for second in [1_272, 1_276, 1_280, 1_284] {
            sample(second, normal, 10240);
        }
        // Four quiet samples were insufficient, even if pressure returns.
        for (second, pages) in [
            (1_288, 11264),
            (1_292, 12288),
            (1_296, 12288),
            (1_300, 13312),
        ] {
            sample(second, warning, pages);
        }
        assert_eq!(
            queries.get(),
            3,
            "a partial recovery cannot rearm the decision"
        );
        for second in [1_304, 1_308, 1_312, 1_316, 1_320] {
            sample(second, normal, 13312);
        }
        for (second, pages) in [
            (1_324, 14336),
            (1_328, 15360),
            (1_332, 15360),
            (1_336, 16384),
        ] {
            sample(second, warning, pages);
        }
        assert_eq!(queries.get(), 4);
        assert_eq!(count(&monitor, "episode_opened"), 2);
        assert_eq!(count(&monitor, "dry_decision"), 2);
        assert_eq!(count(&monitor, "episode_closed"), 1);
        assert_eq!(count(&monitor, "evidence_unknown"), 1);
        assert_eq!(count(&monitor, "evidence_restored"), 1);
    }

    #[test]
    fn pressure_restart_marks_old_pending_observation_and_restarts_evidence() {
        let mut previous = Monitor::new(format!("{:032x}", 1), 1, None);
        for second in [0, 4, 8, 12, 16] {
            previous.observe(at(second, Some(Level::Warning), second * 256), || {
                Some(QueueCounts { held: 0, queued: 0 })
            });
        }
        assert_eq!(count(&previous, "dry_decision"), 1);
        let mut restarted = Monitor::new("epoch-2".into(), 1, Some(&previous.encode().unwrap()));
        let report: serde_json::Value =
            serde_json::from_slice(&restarted.encode().unwrap()).unwrap();
        assert_eq!(report["monitor_epoch"], "epoch-2");
        assert_eq!(report["observed_state"], "unknown");
        let decision = report["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["event"]["kind"] == "dry_decision")
            .unwrap();
        assert_eq!(decision["epoch"], format!("{:032x}", 1));
        assert_eq!(decision["event"]["next_comparable"]["state"], "restarted");
        restarted.observe(at(24, Some(Level::Warning), 32768), || {
            panic!("a restarted observation cannot borrow the earlier epoch's window")
        });
        assert_eq!(count(&restarted, "dry_decision"), 1);
    }

    #[test]
    fn pressure_discards_retained_unexpected_action_or_identity() {
        let mut monitor = Monitor::new(format!("{:032x}", 1), 1, None);
        for second in [0, 4, 8, 12, 16] {
            monitor.observe(at(second, Some(Level::Warning), second * 256), || {
                Some(QueueCounts { held: 0, queued: 0 })
            });
        }
        let report: serde_json::Value = serde_json::from_slice(&monitor.encode().unwrap()).unwrap();
        let controls = [
            ("/events/2/epoch", serde_json::json!("copied-owner-label")),
            (
                "/events/2/event/reason",
                serde_json::json!("copied-job-name"),
            ),
            (
                "/events/2/event/owner_eligibility",
                serde_json::json!("copied-owner-id"),
            ),
            ("/events/2/event/action", serde_json::json!("stop")),
            ("/events/2/event/ran", serde_json::json!(true)),
            ("/events/2/event/queue/held", serde_json::json!(1)),
        ];
        for (path, injected) in controls {
            let mut untrusted = report.clone();
            *untrusted.pointer_mut(path).unwrap() = injected;
            let bytes = serde_json::to_vec(&untrusted).unwrap();
            let restarted = Monitor::new(format!("{:032x}", 2), 2, Some(&bytes));
            assert!(matches!(
                restarted.events[0].event,
                Event::Started {
                    previous_report_ignored: true
                }
            ));
            assert_eq!(restarted.events.len(), 1);
        }
    }

    #[test]
    fn pressure_split_capture_never_seeds_the_paging_baseline() {
        use std::time::Duration;

        use crate::host_memory::validate_capture;

        let limit = Duration::from_millis(INTERVAL_MS);
        let mut monitor = Monitor::new("epoch-1".into(), 1, None);
        let normal = Some(Level::Normal);
        let no_queue_poll =
            || -> Option<QueueCounts> { panic!("quiet samples must not query the queue") };
        monitor.observe(at(4, normal, 100), no_queue_poll);
        let mut split = at(8, normal, 100);
        split.clock = validate_capture(
            Ok(ClockStamp::from_micros(1_000, 6_000_000)),
            Ok(ClockStamp::from_micros(1_010, 8_000_000)),
            limit,
        );
        monitor.observe(split, no_queue_poll);
        assert!(
            matches!(
                monitor.last_observation.unwrap().paging,
                Paging::Unknown {
                    reason: Gap::CaptureSuspended
                }
            ),
            "sleep-spanning capture was not rejected"
        );
        assert!(matches!(monitor.baseline, Some(Baseline::Quarantined(_))));
        monitor.observe(at(12, normal, 65_636), no_queue_poll);
        assert!(matches!(
            monitor.last_observation.unwrap().paging,
            Paging::Unknown {
                reason: Gap::FirstSample
            }
        ));
        monitor.observe(at(16, normal, 65_636), no_queue_poll);
        assert!(matches!(
            monitor.last_observation.unwrap().paging,
            Paging::Observed {
                swap_out_pages: 0,
                ..
            }
        ));

        let long = validate_capture(
            Ok(ClockStamp::from_micros(0, 0)),
            Ok(ClockStamp::from_micros(4_000_001, 4_000_000)),
            limit,
        );
        assert_eq!(long, Err(CaptureError::TooLong));
    }

    #[test]
    fn pressure_streaks_require_comparable_and_quiet_windows() {
        let mut monitor = Monitor::new("epoch-1".into(), 1, None);
        let warning = Some(Level::Warning);
        let normal = Some(Level::Normal);
        for (second, level, pages) in [
            (0, warning, 0),
            (4, warning, 1024),
            (8, warning, 2048),
            (28, warning, 3072),
            (32, warning, 4096),
            (36, warning, 5120),
        ] {
            monitor.observe(at(second, level, pages), || None);
        }
        assert!(
            monitor.episode.is_none(),
            "the gap must break the entry streak"
        );
        for (second, level, pages) in [
            (40, warning, 6144),
            (44, warning, 7168),
            (48, normal, 7168),
            (52, normal, 7168),
            (72, normal, 7168),
            (76, normal, 7168),
            (80, normal, 7168),
            (84, normal, 7168),
        ] {
            monitor.observe(at(second, level, pages), || None);
        }
        assert!(
            monitor.episode.is_some(),
            "the gap must break the recovery streak"
        );
        monitor.observe(at(88, normal, 8192), || None);
        monitor.observe(at(92, normal, 8192), || None);
        assert!(
            monitor.episode.is_some(),
            "active internal paging must block recovery"
        );
        for second in [96, 100, 104] {
            monitor.observe(at(second, normal, 8192), || None);
        }
        assert!(monitor.episode.is_none());
    }

    #[test]
    fn pressure_sleep_between_samples_cannot_bridge_a_streak() {
        for asleep in [0, 5] {
            let mut monitor = Monitor::new("epoch-1".into(), 1, None);
            let warning = Some(Level::Warning);
            for (index, second) in [0, 4, 8, 17, 21].into_iter().enumerate() {
                let mut sample = at(second, warning, (index as u64) * 1024);
                let awake = if second >= 17 {
                    second - asleep
                } else {
                    second
                };
                sample.clock = Ok(ClockStamp::from_micros(
                    awake * 1_000_000,
                    second * 1_000_000,
                ));
                monitor.observe(sample, || None);
                if second == 17 && asleep != 0 {
                    assert!(
                        matches!(
                            monitor.last_observation.unwrap().paging,
                            Paging::Unknown {
                                reason: Gap::InterSampleSuspended
                            }
                        ),
                        "sleep between samples was treated as a comparable window"
                    );
                }
            }
            assert_eq!(monitor.episode.is_some(), asleep == 0);
        }
    }

    #[test]
    fn pressure_decision_keeps_entry_evidence_and_coalesces_follow_up_gaps() {
        let mut monitor = Monitor::new("epoch-1".into(), 1, None);
        for second in [0, 4, 8, 12, 16] {
            monitor.observe(at(second, Some(Level::Warning), second * 256), || {
                Some(QueueCounts { held: 1, queued: 0 })
            });
        }
        monitor.observe(at(40, Some(Level::Normal), 4096), || {
            panic!("an incomparable window cannot make a decision")
        });
        monitor.observe(at(44, Some(Level::Normal), 4096), || {
            Some(QueueCounts { held: 0, queued: 0 })
        });
        assert_eq!(count(&monitor, "dry_decision"), 1);
        assert_eq!(count(&monitor, "episode_closed"), 0);

        for index in 1..=70 {
            let second = 44 + index * 4;
            monitor.mark_published();
            monitor.observe(at(second, None, 4096), || {
                panic!("an incomparable window cannot rearm a decision")
            });
            assert_eq!(monitor.dirty(), matches!(index, 1 | 3));
        }
        monitor.mark_published();
        monitor.observe(at(328, Some(Level::Normal), 4096), || {
            panic!("a later comparable observation cannot rearm a decision")
        });
        assert!(monitor.dirty());
        let report: serde_json::Value = serde_json::from_slice(&monitor.encode().unwrap()).unwrap();
        let events = report["events"].as_array().unwrap();
        assert_eq!(events.len(), 5);
        let decision = &events[2]["event"];
        assert_eq!(decision["reason"], "empty_queue_in_open_pressure_episode");
        assert_eq!(decision["entry_confirmed"]["level"], "warning");
        assert_eq!(decision["decision_sample"]["level"], "normal");
        assert_eq!(decision["unknown_follow_ups"]["count"], 70);
        assert_eq!(
            decision["unknown_follow_ups"]["first"]["sampled_unix_ms"],
            48
        );
        assert_eq!(
            decision["unknown_follow_ups"]["last"]["sampled_unix_ms"],
            324
        );
        assert_eq!(decision["next_comparable"]["state"], "observed");
    }

    #[test]
    fn pressure_finite_episode_exploration() {
        const STEPS: u32 = 5;
        const INPUTS: u32 = 7;
        // Enumerate from a real open episode with an unresolved queue answer.
        // Prefix each sequence with either zero or one recorded dry decision.
        for already_decided in [false, true] {
            for mut path in 0..INPUTS.pow(STEPS) {
                let mut monitor = Monitor::new(format!("{:032x}", 0), 0, None);
                let mut second = 0;
                let mut pages = 0;
                for _ in 0..5 {
                    second += 4;
                    pages += 1024;
                    monitor.observe(at(second, Some(Level::Warning), pages), || {
                        already_decided.then_some(QueueCounts { held: 0, queued: 0 })
                    });
                }
                assert!(monitor.episode.is_some());
                let mut quiet = 0;
                for step in 1..=STEPS {
                    let input = path % INPUTS;
                    path /= INPUTS;
                    if input == 6 {
                        monitor = Monitor::new(
                            format!("{step:032x}"),
                            second,
                            Some(&monitor.encode().unwrap()),
                        );
                        assert!(monitor.episode.is_none());
                        quiet = 0;
                    } else {
                        let previously_open = monitor.episode.is_some();
                        let baseline = matches!(monitor.baseline, Some(Baseline::Ready(_)));
                        second += if input == 4 { 16 } else { 4 };
                        if input != 5 {
                            pages += 1024;
                        }
                        let level = match input {
                            3 => None,
                            5 => Some(Level::Normal),
                            _ => Some(Level::Warning),
                        };
                        quiet = if input == 5 && baseline { quiet + 1 } else { 0 };
                        monitor.observe(at(second, level, pages), || match input {
                            1 => Some(QueueCounts { held: 0, queued: 1 }),
                            2 => None,
                            _ => Some(QueueCounts { held: 0, queued: 0 }),
                        });
                        if previously_open {
                            assert_eq!(monitor.episode.is_none(), quiet >= RECOVERY_SAMPLES);
                        }
                    }
                    let mut recorded = std::collections::HashSet::new();
                    for item in &monitor.events {
                        if let Event::DryDecision {
                            episode,
                            queue,
                            action,
                            ran,
                            ..
                        } = &item.event
                        {
                            assert!(
                                recorded.insert((&item.epoch, *episode)),
                                "the finite exploration found a duplicate dry decision in one epoch"
                            );
                            assert_eq!(
                                (queue.held, queue.queued, action.as_ref(), *ran),
                                (0, 0, None, false)
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn pressure_counter_rollback_cannot_seed_until_the_trusted_floor_returns() {
        for incoming in [false, true] {
            for delay in [0, 16] {
                let mut monitor = Monitor::new("epoch-1".into(), 1, None);
                let sample = |second, pages| {
                    let mut sample = at(second, Some(Level::Normal), pages);
                    if incoming {
                        let swap = sample.swap.as_mut().unwrap();
                        swap.in_pages = pages;
                        swap.out_pages = 0;
                    }
                    sample
                };
                let no_queue_poll =
                    || -> Option<QueueCounts> { panic!("quiet samples must not query the queue") };
                monitor.observe(sample(0, 1_000), no_queue_poll);
                for (second, pages) in [(4, 0), (8, 1), (24, 2)] {
                    monitor.observe(sample(second + delay, pages), no_queue_poll);
                    assert!(
                        matches!(
                            monitor.last_observation.unwrap().paging,
                            Paging::Unknown {
                                reason: Gap::CounterRollback
                            }
                        ),
                        "regressed counters replaced the trusted floor"
                    );
                }
                let mut wrong_units = sample(28 + delay, 1_000);
                wrong_units.swap.as_mut().unwrap().page_bytes = 4_096;
                monitor.observe(wrong_units, no_queue_poll);
                assert!(matches!(
                    monitor.last_observation.unwrap().paging,
                    Paging::Unknown {
                        reason: Gap::PageSizeChanged
                    }
                ));
                monitor.observe(sample(32 + delay, 1_000), no_queue_poll);
                assert!(
                    matches!(
                        monitor.last_observation.unwrap().paging,
                        Paging::Unknown {
                            reason: Gap::FirstSample
                        }
                    ),
                    "restoration must seed without a rate"
                );
                monitor.observe(sample(36 + delay, 1_000), no_queue_poll);
                assert!(matches!(
                    monitor.last_observation.unwrap().paging,
                    Paging::Observed {
                        swap_in_pages: 0,
                        swap_out_pages: 0,
                        ..
                    }
                ));
                monitor.observe(sample(40 + delay, 1_010), no_queue_poll);
                let Paging::Observed {
                    swap_in_pages,
                    swap_out_pages,
                    ..
                } = monitor.last_observation.unwrap().paging
                else {
                    panic!("paging must resume after two compatible samples");
                };
                assert_eq!(
                    (swap_in_pages, swap_out_pages),
                    if incoming { (10, 0) } else { (0, 10) }
                );
            }
        }
    }

    #[test]
    fn pressure_clock_rollback_or_duplicate_requires_a_new_baseline() {
        for clock in [(16, 20), (20, 16), (15, 20), (20, 15)] {
            let mut monitor = Monitor::new("epoch-1".into(), 1, None);
            let warning = Some(Level::Warning);
            for i in 0..5 {
                monitor.observe(at(i * 4, warning, i * 1_024), || {
                    Some(QueueCounts { held: 1, queued: 0 })
                });
            }
            assert!(monitor.episode.is_some());
            let mut rejected = at(20, warning, 8_192);
            rejected.clock = Ok(ClockStamp::from_micros(
                clock.0 * 1_000_000,
                clock.1 * 1_000_000,
            ));
            let no_queue_poll = || -> Option<QueueCounts> {
                panic!("incompatible samples must not query the queue")
            };
            monitor.observe(rejected, no_queue_poll);
            assert!(matches!(
                monitor.last_observation.unwrap().paging,
                Paging::Unknown {
                    reason: Gap::ClockRollbackOrDuplicate
                }
            ));
            assert!(monitor.recent.is_empty());
            assert!(matches!(monitor.state, ObservedState::Unknown));
            monitor.observe(at(24, warning, 4_096), no_queue_poll);
            assert!(matches!(
                monitor.last_observation.unwrap().paging,
                Paging::Unknown {
                    reason: Gap::FirstSample
                }
            ));
            monitor.observe(at(28, warning, 4_096), || None);
            assert!(matches!(
                monitor.last_observation.unwrap().paging,
                Paging::Observed {
                    swap_out_pages: 0,
                    ..
                }
            ));
        }
    }

    #[test]
    fn pressure_invalid_windows_do_not_supply_rates() {
        let between = |previous: Option<Sample>, current| {
            let mut monitor = Monitor::new("epoch-1".into(), 1, None);
            monitor.baseline = previous.map(Baseline::Ready);
            monitor.measure_paging(current)
        };
        let a = at(10, Some(Level::Warning), 100);
        let mut b = at(14, Some(Level::Warning), 200);
        assert!(matches!(between(None, b), Err(Gap::FirstSample)));
        assert!(matches!(
            between(Some(a), a),
            Err(Gap::ClockRollbackOrDuplicate)
        ));
        assert!(matches!(
            between(Some(b), a),
            Err(Gap::ClockRollbackOrDuplicate)
        ));
        assert!(matches!(
            between(Some(a), at(23, None, 200)),
            Err(Gap::StaleInterval)
        ));
        assert!(matches!(
            between(Some(a), at(14, None, 99)),
            Err(Gap::CounterRollback)
        ));
        b.swap.as_mut().unwrap().page_bytes = 4096;
        assert!(matches!(between(Some(a), b), Err(Gap::PageSizeChanged)));
        b.swap = None;
        assert!(matches!(between(Some(a), b), Err(Gap::MissingCounters)));
        b.clock = Err(CaptureError::MissingClock);
        assert!(matches!(between(Some(a), b), Err(Gap::MissingClock)));
    }
}
