use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    DevelopmentDefaults, ENTRY_SAMPLES, EVENT_LIMIT, Event, FollowUp, MAX_WINDOW_US, Observation,
    ObservedState, Paging, RECOVERY_SAMPLES, RetainedEvent,
};

#[derive(Deserialize)]
struct History {
    schema_version: u32,
    basis: String,
    verified_present_health: bool,
    retained_history_authenticated: bool,
    monitor_epoch: String,
    monitor_epoch_unix_ms: u64,
    observed_state: ObservedState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    last_sample: Option<Observation>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    open_episode: Option<u64>,
    development_defaults: DevelopmentDefaults,
    events: Vec<RetainedEvent>,
}

#[derive(Default)]
struct Episode<'a> {
    opening: Option<&'a [Observation]>,
    closing: Option<(&'a [Observation], bool)>,
    decision: Option<&'a Event>,
    current_epoch: bool,
    open_in_report: bool,
}

impl History {
    fn valid_shape(&self) -> bool {
        self.schema_version == 1
            && self.basis == "historical_observation"
            && !self.verified_present_health
            && !self.retained_history_authenticated
            && self.development_defaults.entry_samples == ENTRY_SAMPLES
            && self.development_defaults.recovery_samples == RECOVERY_SAMPLES
            && (1..ENTRY_SAMPLES).contains(&self.development_defaults.active_windows)
            && self.development_defaults.active_bytes_per_second > 0
            && self.open_episode.is_none_or(|id| id > 0)
            && (self.last_sample.is_some()
                || (self.observed_state == ObservedState::Unknown && self.open_episode.is_none()))
            && match self.observed_state {
                ObservedState::Episode => self.open_episode.is_some(),
                ObservedState::Healthy | ObservedState::Watching => self.open_episode.is_none(),
                ObservedState::Unknown => true,
            }
            && self.events.len() <= EVENT_LIMIT
            && self.events.iter().all(RetainedEvent::valid_shape)
            && self.events.last().is_some_and(|last| {
                last.epoch == self.monitor_epoch && last.epoch_unix_ms == self.monitor_epoch_unix_ms
            })
    }

    fn coverage(&self) -> Value {
        let latest = match (self.observed_state, self.last_sample) {
            (ObservedState::Healthy, Some(sample))
                if comparable(&sample)
                    && sample.normal()
                    && !sample
                        .paging
                        .active_at(self.development_defaults.active_bytes_per_second) =>
            {
                "quiet_at_latest_reading"
            }
            (ObservedState::Watching, Some(sample)) if comparable(&sample) => {
                "watching_at_latest_reading"
            }
            (ObservedState::Episode, Some(sample)) if comparable(&sample) => {
                "episode_at_latest_reading"
            }
            _ => "unknown",
        };
        let mut previous_report_ignored = None;
        let mut evidence_changes = Vec::new();
        for record in self
            .events
            .iter()
            .filter(|record| record.epoch == self.monitor_epoch)
        {
            match &record.event {
                Event::Started {
                    previous_report_ignored: ignored,
                } => {
                    previous_report_ignored = Some(*ignored);
                }
                Event::EvidenceUnknown { observation } => {
                    evidence_changes.push(json!({"state": "unknown", "observation": observation}));
                }
                Event::EvidenceRestored { observation } => {
                    evidence_changes.push(json!({"state": "restored", "observation": observation}));
                }
                _ => {}
            }
        }
        json!({"latest": latest, "latest_observation": self.last_sample,
               "current_epoch_start_retained": previous_report_ignored.is_some(),
               "previous_report_ignored": previous_report_ignored, "before_retained_history": "unknown",
               "current_epoch_evidence_changes": evidence_changes})
    }
}

pub fn history(bytes: Option<&[u8]>) -> Value {
    let Some(bytes) = bytes else {
        return json!({"observer": "no_records", "present_pressure": "unknown", "episodes": [],
                      "enable": "chill serve --experimental-pressure-monitor"});
    };
    let Some(report) = serde_json::from_slice::<History>(bytes)
        .ok()
        .filter(History::valid_shape)
    else {
        return unavailable_history();
    };
    let mut index = HashMap::new();
    let mut episodes = Vec::<Episode<'_>>::new();
    for record in &report.events {
        let id = match &record.event {
            Event::EpisodeOpened { episode, .. }
            | Event::DryDecision { episode, .. }
            | Event::EpisodeClosed { episode, .. } => *episode,
            _ => continue,
        };
        if id == 0 {
            return unavailable_history();
        }
        let offset = *index.entry((record.epoch.as_str(), id)).or_insert_with(|| {
            episodes.push(Episode {
                current_epoch: record.epoch == report.monitor_epoch,
                ..Episode::default()
            });
            episodes.len() - 1
        });
        let episode = &mut episodes[offset];
        let invalid_order = match &record.event {
            Event::EpisodeOpened { evidence, .. } => {
                episode.decision.is_some()
                    || episode.closing.is_some()
                    || episode.opening.replace(evidence).is_some()
            }
            Event::EpisodeClosed {
                evidence,
                decision_recorded,
                ..
            } => episode
                .closing
                .replace((evidence, *decision_recorded))
                .is_some(),
            _ => episode.closing.is_some() || episode.decision.replace(&record.event).is_some(),
        };
        if invalid_order {
            return unavailable_history();
        }
    }
    if let Some(id) = report.open_episode {
        let offset = *index
            .entry((report.monitor_epoch.as_str(), id))
            .or_insert_with(|| {
                episodes.push(Episode {
                    current_epoch: true,
                    ..Episode::default()
                });
                episodes.len() - 1
            });
        if episodes[offset].closing.is_some() {
            return unavailable_history();
        }
        episodes[offset].open_in_report = true;
    }
    if episodes.iter().any(|episode| {
        // Retention discards a prefix, so a later closure cannot be absent
        // while earlier evidence remains for a closed episode in this epoch.
        let missing_current_closure =
            episode.current_epoch && !episode.open_in_report && episode.closing.is_none();
        let invalid_follow_up = match episode.decision {
            Some(Event::DryDecision {
                next_comparable: FollowUp::Pending,
                ..
            }) => !episode.open_in_report,
            Some(Event::DryDecision {
                next_comparable: FollowUp::Restarted,
                ..
            }) => episode.current_epoch || episode.closing.is_some(),
            _ => false,
        };
        let contradicted_decision =
            matches!(episode.closing, Some((_, false))) && episode.decision.is_some();
        let opened = episode.opening.and_then(|evidence| evidence.last());
        let closed = episode.closing.and_then(|(evidence, _)| evidence.last());
        let inverted_episode = later_than(opened, closed);
        let inverted_decision = match episode.decision {
            Some(Event::DryDecision {
                entry_confirmed,
                decision_sample,
                ..
            }) => {
                later_than(Some(entry_confirmed), Some(decision_sample))
                    || later_than(opened, Some(decision_sample))
                    || later_than(Some(decision_sample), closed)
            }
            _ => false,
        };
        missing_current_closure
            || invalid_follow_up
            || contradicted_decision
            || inverted_episode
            || inverted_decision
    }) {
        return unavailable_history();
    }
    let episodes = episodes
        .into_iter()
        .map(|episode| {
            let closing = episode.closing.map(|(evidence, _)| evidence);
            let closed = closing.and_then(|evidence| evidence.last());
            let decision = match episode.decision {
                Some(Event::DryDecision {
                    reason,
                    entry_confirmed,
                    queue,
                    decision_sample,
                    next_comparable,
                    unknown_follow_ups,
                    ..
                }) => json!({
                    "state": "retained", "sample": decision_sample, "queue": queue, "reason": reason,
                    "opening_confirmation": entry_confirmed, "observer_action": "none",
                    "next_comparable_after_decision": follow_up(decision_sample, next_comparable, closed),
                    "unknown_follow_up_count": unknown_follow_ups.as_ref().map(|rows| rows.count),
                }),
                _ => {
                    let state = match episode.closing {
                        Some((_, true)) => "recorded_details_not_retained",
                        Some((_, false)) => "none_recorded",
                        None => "unknown",
                    };
                    json!({"state": state, "reason": "unknown"})
                }
            };
            let status = match (closing, episode.open_in_report) {
                (Some(_), _) => "closed_in_history",
                (None, true) => "open_in_latest_report",
                (None, false) => "ended_without_recorded_closure",
            };
            let mut view = json!({
                "status": status,
                "opened": episode.opening.and_then(|evidence| evidence.last()),
                "opening_evidence": episode.opening,
                "opening_context": if episode.opening.is_some() { "retained" } else { "opening_not_retained" },
                "closed": closed,
                "closing_evidence": closing,
                "decision": decision, "owner_action": "unknown",
            });
            if closing.is_some() {
                view["post_close_follow_up"] = json!("not_tracked_by_producer");
            }
            view
        })
        .collect::<Vec<_>>();
    let rule = &report.development_defaults;
    json!({"observer": "historical", "present_pressure": "unknown", "coverage": report.coverage(),
           "latest_epoch_entry_rule": {"entry_samples": rule.entry_samples,
                                  "active_windows": rule.active_windows,
                                  "active_bytes_per_second": rule.active_bytes_per_second},
           "episodes": episodes})
}

fn unavailable_history() -> Value {
    json!({"observer": "unavailable", "present_pressure": "unknown", "episodes": []})
}

fn comparable(observation: &Observation) -> bool {
    observation.level.is_some()
        && observation.mono_us.is_some()
        && matches!(
            observation.paging,
            Paging::Observed {
                interval_us: 1..=MAX_WINDOW_US,
                page_bytes: 1..,
                ..
            }
        )
}

fn later_than(earlier: Option<&Observation>, later: Option<&Observation>) -> bool {
    matches!(
        (earlier.and_then(|sample| sample.mono_us), later.and_then(|sample| sample.mono_us)),
        (Some(earlier), Some(later)) if earlier > later
    )
}

fn follow_up(decision: &Observation, follow_up: &FollowUp, closed: Option<&Observation>) -> Value {
    match follow_up {
        FollowUp::Pending => json!({"state": "none_yet"}),
        FollowUp::Restarted => json!({"state": "monitor_restarted"}),
        FollowUp::Observed { observation }
            if comparable(decision)
                && comparable(observation)
                && !later_than(Some(observation), closed)
                && matches!((decision.mono_us, observation.mono_us),
                (Some(before), Some(after)) if after > before) =>
        {
            json!({"state": "observed", "observation": observation})
        }
        FollowUp::Observed { .. } => json!({"state": "unknown"}),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Ownership {
    Inferred,
    Unknown,
}

#[derive(Deserialize)]
struct Coverage {
    selected: u8,
    attributable: u8,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct Process {
    elapsed_ns: u64,
    cpu_ns: u64,
    footprint_start_bytes: Option<u64>,
    footprint_end_bytes: Option<u64>,
}

#[derive(Deserialize)]
struct AttemptReport {
    ownership: Ownership,
    coverage: Coverage,
    process: Option<Process>,
    requested_interval_seconds: u64,
}

pub fn nominated(bytes: Option<&[u8]>) -> Value {
    let report = bytes.and_then(|bytes| serde_json::from_slice::<AttemptReport>(bytes).ok());
    let (ownership, reason, process) = match &report {
        Some(AttemptReport {
            ownership: Ownership::Inferred,
            coverage:
                Coverage {
                    selected: 1,
                    attributable: 1,
                    reason: None,
                },
            process: Some(process),
            requested_interval_seconds,
            ..
        }) if process.elapsed_ns > 0 && *requested_interval_seconds > 0 => (
            "inferred",
            "sampled process association",
            json!({
                "requested_interval_seconds": requested_interval_seconds,
                "elapsed_ns": process.elapsed_ns,
                "cpu_ns": process.cpu_ns,
                "footprint_start_bytes": process.footprint_start_bytes,
                "footprint_end_bytes": process.footprint_end_bytes,
            }),
        ),
        Some(AttemptReport {
            ownership: Ownership::Unknown,
            coverage:
                Coverage {
                    selected: 1,
                    attributable: 0,
                    reason,
                },
            process: None,
            ..
        }) => ("unknown", sampler_reason(reason.as_deref()), Value::Null),
        _ => (
            "unknown",
            "sample report unavailable or invalid",
            Value::Null,
        ),
    };
    json!({"correlation": "not_correlatable", "correlation_reason": "no shared boot and monotonic interval evidence",
           "ownership": ownership, "reason": reason, "process": process})
}

fn sampler_reason(reason: Option<&str>) -> &str {
    match reason {
        Some(
            reason @ ("selected attempt unavailable"
            | "invalid_attempt_type"
            | "attempt_changed"
            | "registry unavailable"
            | "invalid registry reply"
            | "ambiguous registry match"
            | "selected owner absent from registry"
            | "registry match has no valid process"
            | "conflicting_owner_claim"
            | "process observation unavailable"
            | "registry process changed"
            | "process baseline unavailable"
            | "CPU timebase unavailable"
            | "process identity or CPU interval unavailable"),
        ) => reason,
        _ => "sample did not establish a process association",
    }
}
