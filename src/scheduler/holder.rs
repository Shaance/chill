use std::{io, time::Instant};

use crate::{
    execution::attempt_owner::{AttemptResult, Control, ControlReply, Identity, Startup},
    overlap::Estimate,
    protocol::{Capture, Phase, Status},
    storage::{Record, Storage},
};

pub(super) struct Holder {
    pub state: HolderState,
    pub offer: Option<String>,
    pub next_probe: Option<Instant>,
    pub startup: Option<Startup>,
    pub estimate: Option<Estimate>,
}

impl Holder {
    pub fn new() -> Self {
        Self {
            state: HolderState::Reported(Status::OwnerPending),
            offer: None,
            next_probe: Some(Instant::now()),
            startup: None,
            estimate: None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum HolderState {
    Reported(Status),
    SavingResult,
}

impl HolderState {
    pub fn status(self) -> Status {
        match self {
            Self::Reported(status) => status,
            Self::SavingResult => Status::OwnerPending,
        }
    }

    pub fn saving_result(self) -> bool {
        matches!(self, Self::SavingResult)
    }
}

pub(super) enum Observation {
    Receipt(AttemptResult),
    Contact(HolderState),
    Unavailable(Status),
}

pub(super) fn observe(
    storage: &Storage,
    id: &str,
    record: &Record,
    op: Control,
    startup: Option<&mut Option<Startup>>,
) -> Observation {
    let Some(identity) = identity(id, record) else {
        return Observation::Unavailable(Status::LaunchUnknown);
    };
    if let Ok(Some(result)) = identity.read_receipt(storage.root()) {
        return Observation::Receipt(result);
    }
    match identity.control_with_startup(storage.root(), op, startup) {
        Ok(ControlReply::Status(status)) => Observation::Contact(HolderState::Reported(status)),
        Ok(ControlReply::Finishing) => Observation::Contact(HolderState::SavingResult),
        Err(_) => match identity.read_receipt(storage.root()) {
            Ok(Some(result)) => Observation::Receipt(result),
            _ => Observation::Unavailable(Status::CannotVerify),
        },
    }
}

pub(super) fn late_receipt(
    storage: &Storage,
    id: &str,
    record: &Record,
) -> io::Result<Option<AttemptResult>> {
    if !matches!(record.phase, Phase::Granted) || record.release.is_none() {
        return Ok(None);
    }
    match identity(id, record) {
        Some(identity) => identity.read_receipt(storage.root()),
        None => Ok(None),
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn has_terminal_receipt(
    storage: &Storage,
    id: &str,
    record: &Record,
) -> std::io::Result<bool> {
    match identity(id, record) {
        Some(identity) => Ok(identity.read_receipt(storage.root())?.is_some()),
        None => Ok(false),
    }
}

fn identity(id: &str, record: &Record) -> Option<Identity> {
    Some(Identity {
        id: id.to_owned(),
        nonce: record.nonce?,
    })
}

pub(super) fn apply_receipt(record: &mut Record, result: AttemptResult, mut finished: u64) {
    record.phase = match result {
        AttemptResult::NotLaunched => Phase::Abandoned,
        AttemptResult::SpawnFailed(errno) => Phase::SpawnFailed(errno),
        AttemptResult::Exited {
            outcome,
            captures: [stdout, stderr],
            started_ms,
            finished_ms,
            cancel_requested,
            observed_memory,
        } => {
            if let Some(audit) = &mut record.audit {
                audit.started_ms = Some(started_ms);
                audit.observed_memory = observed_memory;
            }
            finished = finished_ms;
            let capture = stdout.state.max(stderr.state);
            Phase::Exited {
                outcome,
                truncated: capture == Capture::Truncated,
                incomplete: capture == Capture::Incomplete,
                cancel_requested,
            }
        }
    };
    if record.release.is_none() {
        record.boot = None;
    }
    if let Some(audit) = &mut record.audit {
        audit.finished_ms = Some(finished);
    }
}
