use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, Write},
    process::Child,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

use crate::{
    admission_preview::Sampler,
    caller::Caller,
    execution::{
        attempt_owner::{self, Control},
        now_ms,
    },
    head_admission::HeadAdmission,
    history::History,
    host_memory,
    overlap::{Classified, Classifier, Mode, Overlap},
    protocol::{
        Admission, AdmissionWait, AdmissionWaitReason, Audit, Capture, Invocation, OverlapWait,
        OverlapWaitReason, Owner, Phase, Pressure, RecentJob, RecentStatus, Recovery, Release,
        ReleaseOrigin, Reply, Request, SecondSlotAdvice, SecondSlotCheck, SecondSlotInputs, Status,
        WorkloadHistory, check_id,
    },
    recovery::BootEvidence,
    storage::{GrantSlot, PairedGrant, Record, Storage, random},
};

mod holder;
use holder::{Holder, HolderState, Observation};

const OWNER_POLL: Duration = Duration::from_millis(100);
const MAX_QUEUED: usize = 32;
const ADMISSION_CAPACITY: usize = 1;

pub struct Response {
    pub reply: Reply,
    pub output: Option<[File; 2]>,
}

impl Response {
    pub fn error(error: impl Into<String>) -> Self {
        Self {
            reply: Reply::Error(error.into()),
            output: None,
        }
    }
}

pub type Mail = (
    Request,
    Option<u32>,
    Option<Caller>,
    Option<Classified>,
    Sender<Response>,
);

struct Queued {
    id: String,
    record: Record,
    invocation: Invocation,
    caller: Option<Caller>,
    classified: Option<Classified>,
    advice_holder: Option<String>,
}

enum LaunchPlan {
    Standard,
    Reserved(Classified),
}

#[derive(Clone, Copy)]
struct HostComparison {
    sample: host_memory::Sample,
    inputs: SecondSlotInputs,
}

enum GrantCheck {
    Ready(LaunchPlan, Option<HostComparison>),
    AdmissionBlocked,
    KeepPrevious,
    Defer(OverlapWaitReason, Option<HostComparison>),
}

impl GrantCheck {
    fn second_slot_advice(
        &self,
        disk: Option<&AdmissionWait>,
        previous: Option<SecondSlotAdvice>,
    ) -> Option<SecondSlotAdvice> {
        let (check, checked_at_ms, sample) = match *self {
            Self::Ready(_, sample) => (
                SecondSlotCheck::Eligible,
                sample?.sample.sampled_unix_ms,
                sample,
            ),
            Self::Defer(reason, sample) => {
                let check = SecondSlotCheck::Deferred { reason };
                if sample.is_none() && previous.is_some_and(|prior| prior.check == check) {
                    return None;
                }
                (
                    check,
                    sample.map_or_else(now_ms, |host| host.sample.sampled_unix_ms),
                    sample,
                )
            }
            Self::AdmissionBlocked => {
                let wait = disk?;
                let check = match &wait.reason {
                    AdmissionWaitReason::BelowFloor { .. } => SecondSlotCheck::DiskBelowFloor,
                    AdmissionWaitReason::Unknown => SecondSlotCheck::DiskUnavailable,
                };
                (check, wait.checked_at_ms, None)
            }
            Self::KeepPrevious => return None,
        };
        Some(SecondSlotAdvice {
            check,
            checked_at_ms,
            pressure: sample.map(|host| match host.sample.clock.ok().and(host.sample.level) {
                Some(host_memory::Level::Normal) => Pressure::Normal,
                Some(host_memory::Level::Warning) => Pressure::Warning,
                Some(host_memory::Level::Critical) => Pressure::Critical,
                None => Pressure::Unavailable,
            }),
            inputs: Some(sample.map_or_else(Default::default, |host| host.inputs)),
        })
    }
}

enum LateReceipt {
    Adopted,
    Absent,
    Unreadable,
}

struct OwnerProcess {
    child: Child,
    #[cfg(any(target_os = "macos", test))]
    identity: attempt_owner::Identity,
}

#[cfg(any(target_os = "macos", test))]
impl OwnerProcess {
    fn diagnostic_tail(&self, storage: &Storage) -> bool {
        self.identity.control_retired(storage.root())
            && storage.read(&self.identity.id).is_ok_and(|record| {
                record.is_some_and(|record| {
                    record.nonce == Some(self.identity.nonce)
                        && matches!(record.phase, Phase::Exited { .. })
                })
            })
    }
}

pub struct Scheduler {
    storage: Storage,
    admission: Option<Admission>,
    waiting: VecDeque<Queued>,
    cancellation_pending: HashSet<String>,
    holders: BTreeMap<String, Holder>,
    owners: Vec<OwnerProcess>,
    boot: Option<BootEvidence>,
    history: History,
    admission_preview: Sampler,
    head_admission: HeadAdmission,
    overlap: Option<Overlap>,
    overlap_wait: Option<(String, String, OverlapWait)>,
}

impl Scheduler {
    pub fn replay(storage: Storage, boot: Option<BootEvidence>) -> io::Result<Self> {
        let admission = storage.admission()?;
        let (head_admission, overlap) = HeadAdmission::load(storage.root())?;
        #[cfg(any(target_os = "macos", test))]
        let crate::storage::ReplayInventory { ids, observations } = storage.replay_inventory()?;
        #[cfg(not(any(target_os = "macos", test)))]
        let ids = storage.ids()?;
        let records = recovery_records(&storage, ids)?;
        let (legacy, mut interrupted) = interrupted_releases(&storage, &records)?;
        #[cfg(any(target_os = "macos", test))]
        for (id, nonce) in observations {
            let retain = records
                .get(&id)
                .is_some_and(|record| record.retains_observation(nonce));
            if !retain {
                storage.prune_helper_observation(&id, Some(nonce));
            }
        }
        if let Some(id) = legacy {
            storage.write_release_intent(&id, records[&id].nonce)?;
            storage.finish_legacy_release_migration()?;
            interrupted.insert(id);
        }
        for id in &interrupted {
            let record = &records[id];
            if record.release.is_some()
                || (record.nonce.is_some() && !matches!(record.phase, Phase::Granted))
            {
                storage.write(id, record)?;
                storage.clear_release_intent(id);
            }
        }
        let mut scheduler = Self {
            storage,
            admission: Some(admission),
            holders: BTreeMap::new(),
            boot,
            waiting: VecDeque::new(),
            cancellation_pending: HashSet::new(),
            owners: Vec::new(),
            history: History::default(),
            admission_preview: Sampler::new(host_memory::continuous_mono_us()),
            head_admission,
            overlap,
            overlap_wait: None,
        };
        let mut held = Vec::new();
        for (id, mut record) in records {
            if record.release.is_some() {
                scheduler.settle_released(id, &mut record)?;
                continue;
            }
            match record.phase {
                Phase::Queued => scheduler.finish(id, record, Phase::Abandoned)?,
                Phase::Granted => held.push((id, record)),
                _ => {
                    if let Some(finished) = record.audit.and_then(|audit| audit.finished_ms) {
                        if matches!(record.phase, Phase::Exited { .. }) {
                            let cleanup = scheduler.storage.open_output(&id).and_then(|output| {
                                if output.is_none() {
                                    scheduler.storage.prune_output(&id)?;
                                }
                                Ok(())
                            });
                            if let Err(error) = cleanup {
                                let _ = writeln!(
                                    io::stderr().lock(),
                                    "chill: could not repair job {id} output: {error}"
                                );
                            }
                        }
                        scheduler.history.restore(&scheduler.storage, id, finished);
                    }
                }
            }
        }
        for (id, mut record) in held {
            let observation =
                holder::observe(&scheduler.storage, &id, &record, Control::Status, None);
            if let Observation::Receipt(result) = observation {
                scheduler.accept_receipt(&id, &mut record, result)?;
                if interrupted.contains(&id) {
                    scheduler.storage.clear_release_intent(&id);
                }
            } else if matches!(observation, Observation::Unavailable(_))
                && !interrupted.contains(&id)
                && scheduler
                    .boot
                    .as_ref()
                    .zip(record.boot.as_ref())
                    .is_some_and(|(current, original)| current.verifies_reboot(original))
            {
                let released_ms = now_ms();
                record.release_boot = scheduler.boot.clone();
                record.release = Some(Release {
                    origin: ReleaseOrigin::VerifiedReboot,
                    released_ms,
                });
                scheduler.storage.write_release_intent(&id, record.nonce)?;
                scheduler.storage.write(&id, &record)?;
                scheduler.storage.clear_release_intent(&id);
                scheduler.settle_released(id, &mut record)?;
            } else {
                let mut hold = Holder::new();
                Self::remember_contact(&mut hold, &record, observation)?;
                scheduler.holders.insert(id, hold);
            }
        }
        // Make visible state renames durable before accepting clients.
        scheduler.storage.sync_directory()?;
        Ok(scheduler)
    }

    pub fn run(&mut self, inbox: Receiver<Mail>) -> io::Result<()> {
        self.run_with(inbox, Instant::now, Self::advance)
    }

    fn run_with(
        &mut self,
        inbox: Receiver<Mail>,
        clock: impl Fn() -> Instant,
        mut advance: impl FnMut(&mut Self) -> io::Result<()>,
    ) -> io::Result<()> {
        loop {
            advance(self)?;
            let mut timeout = self
                .holders
                .is_empty()
                .then(|| self.head_admission.retry_in_at(clock()))
                .flatten();
            if !self.owners.is_empty()
                || self.holders.values().any(|hold| hold.next_probe.is_some())
            {
                timeout = Some(timeout.map_or(OWNER_POLL, |retry| retry.min(OWNER_POLL)));
            }
            let message = if let Some(timeout) = timeout {
                match inbox.recv_timeout(timeout) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(io::Error::other("listener stopped"));
                    }
                }
            } else {
                inbox.recv().map_err(io::Error::other)?
            };
            let (request, peer_uid, caller, classified, reply) = message;
            let response = self
                .handle(request, peer_uid, caller, classified)
                .unwrap_or_else(|error| Response::error(format!("request failed: {error}")));
            let _ = reply.send(response);
        }
    }

    pub fn classifier(&self) -> Option<Classifier> {
        self.overlap.as_ref()?.classifier()
    }

    fn observes_second_slot(&self) -> bool {
        self.overlap.as_ref().map(Overlap::mode) == Some(Mode::Observe)
    }

    fn handle(
        &mut self,
        request: Request,
        peer_uid: Option<u32>,
        caller: Option<Caller>,
        classified: Option<Classified>,
    ) -> io::Result<Response> {
        match request {
            Request::Submit {
                id,
                invocation,
                owner,
            } => self.submit(id, invocation, owner, None, classified),
            Request::Run { id, invocation } => {
                let caller = caller.expect("ingress verifies the caller before forwarding run");
                self.submit(id, invocation, None, Some(caller), classified)
            }
            Request::Active => {
                let mut jobs = Vec::new();
                for (id, hold) in &self.holders {
                    let record = self
                        .storage
                        .read(id)?
                        .ok_or_else(|| io::Error::other("missing held grant"))?;
                    jobs.push((id.clone(), hold.state.status(), record.owner));
                }
                jobs.extend(
                    self.waiting
                        .iter()
                        .map(|job| (job.id.clone(), Status::Queued, job.record.owner.clone())),
                );
                Ok(Response {
                    reply: Reply::Active(jobs),
                    output: None,
                })
            }
            Request::Recent => self.recent(),
            Request::Admission(None) => self.change_admission(None),
            Request::Admission(Some(admission)) => {
                if admission == Admission::Retiring
                    || self.admission_for_mutation()? == Admission::Retiring
                {
                    if admission == Admission::Open && self.admission.is_none() {
                        // A failed sync left our Retiring rename visible. Keep
                        // Open fenced and confirm that same mode before reporting it.
                        let confirmation = self.change_admission(Some(Admission::Retiring))?;
                        if matches!(confirmation.reply, Reply::Error(_)) {
                            return Ok(confirmation);
                        }
                    }
                    return Ok(Response::error(
                        "service is retiring; only managed service resume may reopen admission",
                    ));
                }
                self.change_admission(Some(admission))
            }
            #[cfg(target_os = "macos")]
            Request::Retire => self.retire(),
            Request::Observe { id, output } => {
                check_id(&id)?;
                if self
                    .holders
                    .get(&id)
                    .is_some_and(|hold| matches!(hold.state.status(), Status::OwnerPending))
                {
                    self.refresh_holder(&id, Control::Status)?;
                }
                match self.read_job(&id)? {
                    Some(record) => self.response(&id, &record, output),
                    None => Ok(Response::error("unknown job ID")),
                }
            }
            Request::Cancel { id } => self.cancel(id),
            Request::Release { id, offer } => match peer_uid {
                Some(uid) => self.release(id, offer, uid),
                None => Ok(Response::error("local peer credentials unavailable")),
            },
        }
    }

    fn admission_for_mutation(&self) -> io::Result<Admission> {
        // A failed sync can leave a visible retirement rename. Treat it as
        // protected until an explicit managed operation confirms a write.
        match self.admission {
            Some(admission) => Ok(admission),
            None => self.storage.admission(),
        }
    }

    fn change_admission(&mut self, preference: Option<Admission>) -> io::Result<Response> {
        if let Some(admission) = preference
            && self.admission != Some(admission)
        {
            if let Err(error) = self.storage.write_admission(admission) {
                // An unsynced rename may be visible. Require a confirmed write
                // before admitting another job in this scheduler lifetime.
                self.admission = None;
                return Ok(Response::error(format!(
                    "service admission change could not be confirmed: {error}"
                )));
            }
            self.admission = Some(admission);
        }
        Ok(Response {
            reply: Reply::Admission(self.admission),
            output: None,
        })
    }

    #[cfg(any(target_os = "macos", test))]
    fn retire(&mut self) -> io::Result<Response> {
        if !self.holders.is_empty()
            || !self.waiting.is_empty()
            || self
                .owners
                .iter()
                .any(|owner| !owner.diagnostic_tail(&self.storage))
        {
            return Ok(Response::error(
                "service is not idle; wait for queued work and execution owners to settle",
            ));
        }
        if self.admission_for_mutation()? == Admission::Open {
            return Ok(Response::error("pause the service before removing it"));
        }
        if let Some(blocker) = retirement_blocker(&self.storage, self.boot.as_ref())? {
            return Ok(Response::error(blocker));
        }
        self.change_admission(Some(Admission::Retiring))
    }

    fn submit(
        &mut self,
        id: String,
        invocation: Invocation,
        label: Option<String>,
        caller: Option<Caller>,
        classified: Option<Classified>,
    ) -> io::Result<Response> {
        self.submit_with(id, invocation, label, caller, classified, || {
            host_memory::read(host_memory::CAPTURE_LIMIT)
        })
    }

    fn submit_with(
        &mut self,
        id: String,
        mut invocation: Invocation,
        label: Option<String>,
        caller: Option<Caller>,
        classified: Option<Classified>,
        read_sample: impl FnOnce() -> host_memory::Sample,
    ) -> io::Result<Response> {
        check_id(&id)?;
        invocation.validate()?;
        if label.as_ref().is_some_and(|label| {
            label.trim().is_empty() || label.len() > 128 || label.chars().any(char::is_control)
        }) {
            return Ok(Response::error(
                "owner label must be 1 to 128 bytes of printable text",
            ));
        }
        let fingerprint = self.storage.fingerprint(&invocation)?;
        if let Some(record) = self.read_job(&id)? {
            if record.fingerprint != fingerprint {
                return Ok(Response::error(
                    "key conflict: this ID belongs to a different request",
                ));
            }
            if caller.is_some() || matches!(record.owner, Some(Owner::Caller(_))) {
                return Ok(Response::error(
                    "ID already exists; use wait or status to rejoin",
                ));
            }
            if let Some(label) = label {
                let matches = match &record.owner {
                    Some(Owner::Named(saved)) => label == *saved,
                    _ => label == format!("key:{id}"),
                };
                if !matches {
                    return Ok(Response::error(
                        "key conflict: this ID has a different owner label",
                    ));
                }
            }
            return self.response(&id, &record, false);
        }
        if self.admission != Some(Admission::Open) {
            let mode = self.admission.map_or("unconfirmed", Admission::label);
            return Ok(Response::error(format!(
                "service admission is {mode}; no request was accepted"
            )));
        }
        if let Some(blocker) = self.blocking_offer() {
            return Ok(Response::error(format!(
                "slot blocked by launch-unknown job {blocker}; no request was accepted"
            )));
        }
        if self.waiting.len() >= MAX_QUEUED {
            return Ok(Response::error(if caller.is_some() {
                "queue full; no request was accepted"
            } else {
                "queue full; retry with the same ID"
            }));
        }
        let slot_occupied = !self.holders.is_empty();
        let preview = (!self.observes_second_slot())
            .then(|| self.admission_preview.preview(slot_occupied, read_sample()));
        let record = Record {
            fingerprint,
            owner: caller
                .as_ref()
                .map(|caller| Owner::Caller(caller.pid))
                .or_else(|| label.map(Owner::Named)),
            phase: Phase::Queued,
            boot: None,
            release: None,
            release_boot: None,
            nonce: None,
            paired_grant: None,
            audit: Some(Audit {
                slot_occupied,
                submitted_ms: now_ms(),
                granted_ms: None,
                started_ms: None,
                finished_ms: None,
                admission_preview: preview.as_ref().map(|(_, advice)| *advice),
                observed_memory: None,
                second_slot_advice: None,
            }),
        };
        self.storage
            .write(&id, &record)
            .map_err(|error| io::Error::other(format!("could not confirm acceptance: {error}")))?;
        if let Some((next_sampler, _)) = preview {
            self.admission_preview = next_sampler;
        }
        self.waiting.push_back(Queued {
            id,
            record,
            invocation,
            caller,
            classified,
            advice_holder: None,
        });
        let job = self
            .waiting
            .back()
            .expect("the accepted job was just queued");
        self.response(&job.id, &job.record, false)
    }

    fn release(&mut self, id: String, offer: String, peer_uid: u32) -> io::Result<Response> {
        check_id(&id)?;
        check_id(&offer)?;
        let stale = Response {
            reply: Reply::StaleRelease,
            output: None,
        };
        let Some(mut record) = self.storage.read(&id)? else {
            return Ok(stale);
        };
        let matches = |hold: &Holder| hold.offer.as_deref() == Some(&offer);
        let matches_hold = self.holders.get(&id).is_some_and(matches);
        if matches_hold && record.release.is_none() {
            self.refresh_holder(&id, Control::Status)?;
            if !self.holders.get(&id).is_some_and(matches) {
                return Ok(stale);
            }
        }
        let finished = match &record.release {
            Some(Release {
                origin: ReleaseOrigin::Operator { offer: saved, .. },
                released_ms,
            }) if saved == &offer => *released_ms,
            None if matches_hold => {
                let released_ms = now_ms();
                record.release = Some(Release {
                    origin: ReleaseOrigin::Operator { offer, peer_uid },
                    released_ms,
                });
                // An earlier failed intent sync may have left the ID visible.
                self.storage.write_release_intent(&id, record.nonce)?;
                released_ms
            }
            _ => return Ok(stale),
        };
        if matches_hold {
            if !self.has_current_intent(&id, &record)? {
                return Err(crate::invalid("missing release intent for held decision"));
            }
            // A visible release can still be awaiting durability. Write the same decision again.
            self.storage.write(&id, &record)?;
            self.storage.clear_release_intent(&id);
            self.holders.remove(&id);
            if record.audit.is_some() && record.nonce.is_none() {
                self.history.restore(&self.storage, id.clone(), finished);
            }
        }
        if !matches_hold
            && matches!(
                self.accept_late_receipt(&id, &mut record)?,
                LateReceipt::Adopted
            )
        {
            self.restore_receipt_history(&id, &record);
        }
        self.response(&id, &record, false)
    }

    fn cancel(&mut self, id: String) -> io::Result<Response> {
        check_id(&id)?;
        self.refresh_holder(&id, Control::Cancel)?;
        let Some(mut record) = self.read_job(&id)? else {
            return Ok(Response::error("unknown job ID"));
        };
        match record.phase {
            Phase::Granted => return self.response(&id, &record, false),
            Phase::Cancelled if !self.cancellation_pending.contains(&id) => {
                return self.response(&id, &record, false);
            }
            Phase::Exited {
                cancel_requested: Some(_),
                ..
            } => return self.response(&id, &record, false),
            Phase::Abandoned => return Ok(Response::error("cannot cancel: job was abandoned")),
            Phase::OwnerDeparted | Phase::OwnerUnverified(_) => {
                return self.response(&id, &record, false);
            }
            Phase::Exited { .. } | Phase::SpawnFailed(_) => {
                return Ok(Response::error("cannot cancel: job already finished"));
            }
            Phase::Cancelled | Phase::Queued => {}
        }
        if let Some(index) = self.waiting.iter().position(|job| job.id == id) {
            let queued = self.waiting.remove(index).expect("queued job found");
            if index == 0 {
                self.head_admission.clear();
            }
            if let Some(audit) = record.audit.as_mut() {
                audit.second_slot_advice = queued
                    .record
                    .audit
                    .and_then(|audit| audit.second_slot_advice);
            }
        }
        let finished = mark_finished(&mut record, Phase::Cancelled);
        // Failed writes can leave either phase on disk. Withhold confirmation until
        // an explicit retry completes a fresh write, and never requeue the invocation.
        if let Err(error) = self.storage.write(&id, &record) {
            self.cancellation_pending.insert(id);
            return Ok(Response::error(format!(
                "cancellation could not be confirmed: {error}; this job will not launch; retry cancellation"
            )));
        }
        self.cancellation_pending.remove(&id);
        self.history.remember(&self.storage, id.clone(), finished);
        self.response(&id, &record, false)
    }

    fn recent(&self) -> io::Result<Response> {
        let mut jobs = Vec::new();
        let mut fingerprints = Vec::new();
        for (id, hold) in &self.holders {
            let record = self
                .storage
                .read(id)?
                .ok_or_else(|| io::Error::other("missing held grant"))?;
            fingerprints.push(record.fingerprint);
            jobs.push(RecentJob {
                id: id.clone(),
                status: RecentStatus::Job(hold.state.status()),
                audit: record.audit,
                workload_history: None,
                slot_released: false,
                saving_result: hold.state.saving_result(),
            });
        }
        for job in &self.waiting {
            fingerprints.push(job.record.fingerprint.clone());
            jobs.push(RecentJob {
                id: job.id.clone(),
                status: RecentStatus::Job(Status::Queued),
                audit: job.record.audit,
                workload_history: None,
                slot_released: false,
                saving_result: false,
            });
        }
        let subjects = jobs.len();
        let mut workloads: HashMap<_, _> = fingerprints
            .iter()
            .map(|fingerprint| (fingerprint.as_str(), WorkloadHistory::default()))
            .collect();
        for id in self.history.newest_first() {
            let record = self
                .storage
                .read(id)?
                .ok_or_else(|| io::Error::other("missing retained job"))?;
            if let Some(workload) = workloads.get_mut(record.fingerprint.as_str())
                && !jobs[..subjects].iter().any(|job| job.id == id)
            {
                workload.observe(&record);
            }
            let status = match record.phase {
                Phase::Exited {
                    outcome,
                    cancel_requested,
                    ..
                } => RecentStatus::Exited {
                    outcome,
                    cancel_requested,
                },
                _ => {
                    let Reply::Job { status, .. } = self.response(id, &record, false)?.reply else {
                        unreachable!("job responses contain status")
                    };
                    RecentStatus::Job(status)
                }
            };
            jobs.push(RecentJob {
                id: id.to_owned(),
                status,
                audit: record.audit,
                workload_history: None,
                slot_released: record.release.is_some(),
                saving_result: false,
            });
        }
        for (job, fingerprint) in jobs[..subjects].iter_mut().zip(&fingerprints) {
            job.workload_history = Some(workloads[fingerprint.as_str()]);
        }
        Ok(Response {
            reply: Reply::Recent(jobs),
            output: None,
        })
    }

    fn response(&self, id: &str, record: &Record, fetch: bool) -> io::Result<Response> {
        let mut output = None;
        let cancellation_pending = self.cancellation_pending.contains(id);
        let holder = self.holders.get(id);
        let recovery = match holder.and_then(|hold| hold.offer.as_ref()) {
            Some(offer) => Some(Recovery::Offer(offer.clone())),
            _ => record
                .release
                .clone()
                .map(|release| Recovery::Released(Box::new(release))),
        };
        let status = match record.phase {
            _ if cancellation_pending => Status::CancellationPending,
            Phase::Queued => {
                // The rename may have succeeded after a failed acceptance, but only a full sync
                // admits the request to the live queue.
                if self.waiting.iter().any(|job| job.id == id) {
                    Status::Queued
                } else {
                    Status::AcceptanceUnknown
                }
            }
            Phase::Cancelled => Status::Cancelled,
            Phase::OwnerDeparted => Status::OwnerDeparted,
            Phase::OwnerUnverified(error) => Status::OwnerUnverified(error),
            Phase::Granted => holder.map_or(Status::LaunchUnknown, |hold| hold.state.status()),
            Phase::Exited {
                outcome,
                truncated,
                incomplete,
                cancel_requested,
            } => {
                let files = if record.audit.is_some() {
                    self.storage.open_output(id)?
                } else {
                    None
                };
                let retained = files.is_some();
                if fetch {
                    output = files;
                }
                Status::Exited {
                    outcome,
                    capture: match (truncated, incomplete) {
                        (_, true) => Capture::Incomplete,
                        (true, false) => Capture::Truncated,
                        (false, false) => Capture::Complete,
                    },
                    retained,
                    cancel_requested,
                }
            }
            Phase::SpawnFailed(error) => Status::SpawnFailed(error),
            Phase::Abandoned => Status::Abandoned,
        };
        let lengths = match &output {
            Some([out, err]) => Some([out.metadata()?.len(), err.metadata()?.len()]),
            None => None,
        };
        let mut audit = if cancellation_pending {
            None
        } else {
            record.audit
        };
        let queued = matches!(status, Status::Queued);
        let live_head = self
            .waiting
            .front()
            .filter(|head| queued && head.id == id && self.holders.len() == 1);
        let live_pair = |holder: &str| live_head.filter(|_| self.holders.contains_key(holder));
        if queued && let Some(audit) = audit.as_mut() {
            audit.second_slot_advice = live_head
                .and_then(|head| head.advice_holder.as_deref())
                .and_then(live_pair)
                .filter(|_| self.blocking_offer().is_none())
                .and_then(|head| head.record.audit?.second_slot_advice);
        }
        Ok(Response {
            reply: Reply::Job {
                status,
                saving_result: matches!(status, Status::OwnerPending)
                    && holder.is_some_and(|hold| hold.state.saving_result()),
                owner: record.owner.clone(),
                lengths,
                recovery,
                audit: audit.map(Box::new),
                overlap_wait: self
                    .overlap_wait
                    .as_ref()
                    .filter(|(head, holder, _)| head == id && live_pair(holder).is_some())
                    .map(|(_, _, wait)| *wait),
                admission_wait: if queued
                    && (!self.observes_second_slot() || self.holders.is_empty())
                {
                    self.head_admission.wait_for(id).cloned().map(Box::new)
                } else {
                    None
                },
                critical_pressure_checked_at_ms: if queued
                    && self.holders.is_empty()
                    && self.waiting.front().is_some_and(|head| head.id == id)
                {
                    self.head_admission.critical_pressure_at(id)
                } else {
                    None
                },
            },
            output,
        })
    }

    fn advance(&mut self) -> io::Result<()> {
        self.advance_with(
            Instant::now,
            host_memory::read_resources,
            host_memory::read_pressure,
        )
    }

    fn advance_with(
        &mut self,
        clock: impl Fn() -> Instant,
        read_host: impl Fn() -> host_memory::Resources,
        read_pressure: impl Fn() -> Option<host_memory::Level>,
    ) -> io::Result<()> {
        let now = clock();
        self.owners
            .retain_mut(|owner| match owner.child.try_wait() {
                Ok(None) => true,
                Err(error) => error.kind() == io::ErrorKind::Interrupted,
                Ok(Some(_)) => false,
            });
        let due: Vec<_> = self
            .holders
            .iter()
            .filter(|(_, hold)| hold.next_probe.is_some_and(|when| when <= clock()))
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            self.refresh_holder(&id, Control::Status)?;
        }
        let observing_pair = self.observes_second_slot() && self.holders.len() == 1;
        let capacity = if self.overlap.as_ref().map(Overlap::mode) == Some(Mode::Grant) {
            2
        } else {
            ADMISSION_CAPACITY
        };
        if (self.holders.len() >= capacity && !observing_pair) || self.blocking_offer().is_some() {
            self.head_admission.clear();
            self.overlap_wait = None;
            return Ok(());
        }

        while let Some(head) = self.waiting.front() {
            let held = self.holders.first_key_value();
            if self.overlap_wait.as_ref().is_some_and(|(job, owner, _)| {
                job != &head.id || held.is_none_or(|(id, _)| id != owner)
            }) {
                self.overlap_wait = None;
            }
            let check = Self::grant_plan(
                head,
                held.map(|(_, holder)| holder),
                self.overlap.as_mut(),
                &mut self.head_admission,
                now,
                &clock,
                &read_host,
            );
            let critical = held.is_none()
                && matches!(check, GrantCheck::Ready(..))
                && read_pressure() == Some(host_memory::Level::Critical);
            // Check a keyless caller after resource reads and before claiming a permit.
            let withdrawal = match head.caller.as_ref().map(Caller::departed) {
                None | Some(Ok(false)) => None,
                Some(Ok(true)) => Some(Phase::OwnerDeparted),
                Some(Err(error)) => Some(Phase::OwnerUnverified(
                    error.raw_os_error().unwrap_or(libc::EIO),
                )),
            };
            if observing_pair && withdrawal.is_none() {
                let (holder_id, _) = held.expect("serial advice requires exactly one holder");
                let previous = (head.advice_holder.as_ref() == Some(holder_id))
                    .then(|| head.record.audit.and_then(|audit| audit.second_slot_advice))
                    .flatten();
                if let Some(advice) =
                    check.second_slot_advice(self.head_admission.wait_for(&head.id), previous)
                {
                    let holder_id = holder_id.clone();
                    let head = self.waiting.front_mut().expect("FIFO head just inspected");
                    head.advice_holder = Some(holder_id);
                    if let Some(audit) = head.record.audit.as_mut() {
                        audit.second_slot_advice = Some(advice);
                    }
                }
                // Advisory readiness ends here. Only the dispatch path can mint a permit.
                return Ok(());
            }
            let plan = match (check, withdrawal) {
                (GrantCheck::Ready(plan, _), None) => Some(plan),
                (_, Some(_)) => None,
                (GrantCheck::Defer(reason, sample), None) => {
                    let (holder_id, _) = held.expect("an overlap denial requires a holder");
                    let previously_checked = self
                        .overlap_wait
                        .as_ref()
                        .is_some_and(|(_, _, wait)| wait.reason == reason);
                    if sample.is_some() || !previously_checked {
                        self.overlap_wait = Some((
                            head.id.clone(),
                            holder_id.clone(),
                            OverlapWait {
                                checked_at_ms: sample
                                    .map_or_else(now_ms, |host| host.sample.sampled_unix_ms),
                                reason,
                            },
                        ));
                    }
                    return Ok(());
                }
                (GrantCheck::KeepPrevious, None) => return Ok(()),
                (GrantCheck::AdmissionBlocked, None) => {
                    self.overlap_wait = None;
                    return Ok(());
                }
            };
            if critical && withdrawal.is_none() {
                self.head_admission
                    .hold_for_critical_pressure(&head.id, clock());
                return Ok(());
            }
            self.head_admission.clear();
            self.overlap_wait = None;
            let Queued {
                id,
                mut record,
                invocation,
                ..
            } = self.waiting.pop_front().expect("FIFO head just inspected");
            if let Some(phase) = withdrawal {
                self.finish(id, record, phase)?;
                continue;
            }
            let classified = match plan.expect("an eligible head has a launch plan") {
                LaunchPlan::Standard => None,
                LaunchPlan::Reserved(classified) => Some(classified),
            };
            if let Some(peer_id) = self.holders.keys().next() {
                let peer = self
                    .storage
                    .read(peer_id)?
                    .filter(unresolved_grant)
                    .ok_or_else(|| io::Error::other("missing held grant"))?;
                record.paired_grant = Some(PairedGrant {
                    slot: peer.grant_slot().other(),
                    peer_id: peer_id.clone(),
                    peer_nonce: peer
                        .nonce
                        .ok_or_else(|| io::Error::other("held grant has no nonce"))?,
                });
            }
            let permit = self
                .storage
                .grant(&id, &mut record, now_ms(), self.boot.as_ref())?;
            let mut holder = Holder::new();
            holder.estimate = classified.as_ref().map(|candidate| candidate.estimate);
            self.holders.insert(id.clone(), holder);
            let executable = classified.map(|candidate| candidate.executable);
            let handoff = std::env::current_exe().and_then(|binary| {
                attempt_owner::start(&binary, self.storage.root(), permit, invocation, executable)
            });
            let (child, ready) = match handoff {
                Ok(handoff) => handoff,
                Err(error) => {
                    // The outer error precedes transmission of the private grant.
                    let errno = error.raw_os_error().unwrap_or(libc::EIO);
                    self.finish(id.clone(), record, Phase::SpawnFailed(errno))?;
                    self.holders.remove(&id);
                    continue;
                }
            };
            self.owners.push(OwnerProcess {
                child,
                #[cfg(any(target_os = "macos", test))]
                identity: attempt_owner::Identity {
                    id: id.clone(),
                    nonce: record.nonce.expect("a durable permit recorded its nonce"),
                },
            });
            if let Ok(ready) = ready {
                // Ambiguous delivery stays held until exact owner evidence arrives.
                let startup = ready.go().ok();
                self.holders
                    .get_mut(&id)
                    .expect("this grant has a holder")
                    .startup = startup;
            }
            break;
        }
        self.head_admission.clear();
        self.overlap_wait = None;
        Ok(())
    }

    fn grant_plan(
        head: &Queued,
        held: Option<&Holder>,
        overlap: Option<&mut Overlap>,
        admission: &mut HeadAdmission,
        now: Instant,
        clock: &impl Fn() -> Instant,
        read_host: impl FnOnce() -> host_memory::Resources,
    ) -> GrantCheck {
        use OverlapWaitReason::*;
        match (overlap, held) {
            (Some(overlap), Some(hold)) => {
                if !matches!(hold.state.status(), Status::Running { .. }) {
                    admission.clear();
                    return GrantCheck::Defer(HolderNotRunning, None);
                }
                let Some(held) = hold.estimate else {
                    admission.clear();
                    return GrantCheck::Defer(IncumbentEstimateUnavailable, None);
                };
                let Some(candidate) = &head.classified else {
                    admission.clear();
                    return GrantCheck::Defer(CandidateUnclassified, None);
                };
                let Some(scratch) = overlap.combined_scratch(held, candidate.estimate) else {
                    admission.clear();
                    return GrantCheck::Defer(ReserveBudget, None);
                };
                if !overlap.begin_probe(now) {
                    return GrantCheck::KeepPrevious;
                }
                if !admission.allows_disk(&head.id, scratch, clock) {
                    return GrantCheck::AdmissionBlocked;
                }
                let sample = read_host();
                let (decision, inputs) = overlap.check_host(sample);
                let host = HostComparison {
                    sample: sample.memory,
                    inputs,
                };
                match decision {
                    Ok(()) => {
                        GrantCheck::Ready(LaunchPlan::Reserved(candidate.clone()), Some(host))
                    }
                    Err(reason) => GrantCheck::Defer(reason, Some(host)),
                }
            }
            (_, held) => {
                let allowed = if held.is_none() {
                    admission.allows_first(&head.id, clock)
                } else {
                    admission.allows_disk(&head.id, 0, clock)
                };
                if !allowed {
                    return GrantCheck::AdmissionBlocked;
                }
                let plan = head
                    .classified
                    .clone()
                    .map_or(LaunchPlan::Standard, LaunchPlan::Reserved);
                GrantCheck::Ready(plan, None)
            }
        }
    }

    fn blocking_offer(&self) -> Option<&str> {
        self.holders
            .iter()
            .find_map(|(id, hold)| hold.offer.as_ref().map(|_| id.as_str()))
    }

    fn refresh_holder(&mut self, id: &str, control: Control) -> io::Result<()> {
        let Some(hold) = self.holders.get_mut(id) else {
            return Ok(());
        };
        let mut record = self
            .storage
            .read(id)?
            .ok_or_else(|| io::Error::other("missing held grant"))?;
        // A failed release write can leave a visible decision. Its original
        // offer stays pinned until that exact decision is made durable.
        if record.release.is_some() {
            hold.next_probe = None;
            return Ok(());
        }
        let observation =
            holder::observe(&self.storage, id, &record, control, Some(&mut hold.startup));
        if let Observation::Receipt(result) = observation {
            let interrupted = self.has_current_intent(id, &record)?;
            self.accept_receipt(id, &mut record, result)?;
            if interrupted {
                self.storage.clear_release_intent(id);
            }
            self.holders.remove(id);
        } else {
            if matches!(
                observation,
                Observation::Contact(HolderState::Reported(
                    Status::Running { .. }
                        | Status::Cancelling { .. }
                        | Status::SignalUnavailable { .. }
                ))
            ) && let Some(audit) = &mut record.audit
                && audit.started_ms.is_none()
            {
                audit.started_ms = Some(now_ms());
                self.storage.write(id, &record)?;
            }
            Self::remember_contact(hold, &record, observation)?;
        }
        Ok(())
    }

    fn remember_contact(
        hold: &mut Holder,
        record: &Record,
        observation: Observation,
    ) -> io::Result<()> {
        hold.next_probe = record.nonce.map(|_| Instant::now() + OWNER_POLL);
        match observation {
            Observation::Contact(state) => {
                hold.offer = None;
                hold.state = state;
            }
            Observation::Unavailable(status) => {
                if hold.offer.is_none() {
                    hold.offer = Some(format!("{:032x}", u128::from_be_bytes(random()?)));
                }
                hold.state = HolderState::Reported(status);
            }
            Observation::Receipt(_) => {
                unreachable!("the actor adopts receipts before tracking contact")
            }
        }
        Ok(())
    }

    fn read_job(&mut self, id: &str) -> io::Result<Option<Record>> {
        let Some(mut record) = self.storage.read(id)? else {
            return Ok(None);
        };
        if !self.holders.contains_key(id)
            && matches!(
                self.accept_late_receipt(id, &mut record)?,
                LateReceipt::Adopted
            )
        {
            self.restore_receipt_history(id, &record);
        }
        Ok(Some(record))
    }

    fn has_current_intent(&self, id: &str, record: &Record) -> io::Result<bool> {
        let Some(intent) = self.storage.release_intent(id)? else {
            return Ok(false);
        };
        validate_release_grant(Some(record), intent.nonce)?;
        Ok(true)
    }

    fn accept_late_receipt(&self, id: &str, record: &mut Record) -> io::Result<LateReceipt> {
        let result =
            match holder::late_receipt(&self.storage, id, record) {
                Ok(Some(result)) => result,
                Ok(None) => return Ok(LateReceipt::Absent),
                Err(error) => {
                    if record.release.as_ref().is_some_and(|release| {
                        matches!(release.origin, ReleaseOrigin::VerifiedReboot)
                    }) {
                        let _ = writeln!(
                            io::stderr().lock(),
                            "chill: could not read job {id} receipt ({:?})",
                            error.kind()
                        );
                    }
                    return Ok(LateReceipt::Unreadable);
                }
            };
        holder::apply_receipt(record, result, now_ms());
        self.storage.write(id, record)?;
        Ok(LateReceipt::Adopted)
    }

    fn settle_released(&mut self, id: String, record: &mut Record) -> io::Result<()> {
        let receipt = self.accept_late_receipt(&id, record)?;
        let release = record.release.as_ref().expect("release preserved");
        if let Some(audit) = record.audit
            && (record.nonce.is_none()
                || !matches!(record.phase, Phase::Granted)
                || (matches!(release.origin, ReleaseOrigin::VerifiedReboot)
                    && matches!(receipt, LateReceipt::Absent)))
        {
            // The verified reboot ended the old owner. An unreadable receipt
            // could still supply its exact result and must keep its captures.
            self.history.restore(
                &self.storage,
                id,
                audit.finished_ms.unwrap_or(release.released_ms),
            );
        }
        Ok(())
    }

    fn accept_receipt(
        &mut self,
        id: &str,
        record: &mut Record,
        result: attempt_owner::AttemptResult,
    ) -> io::Result<()> {
        holder::apply_receipt(record, result, now_ms());
        self.storage.write(id, record)?;
        self.restore_receipt_history(id, record);
        Ok(())
    }

    fn restore_receipt_history(&mut self, id: &str, record: &Record) {
        if let Some(finished) = record.audit.and_then(|audit| audit.finished_ms) {
            self.history.restore(&self.storage, id.to_owned(), finished);
        }
    }

    fn finish(&mut self, id: String, mut record: Record, phase: Phase) -> io::Result<()> {
        let finished = mark_finished(&mut record, phase);
        self.storage.write(&id, &record)?;
        self.history.remember(&self.storage, id, finished);
        Ok(())
    }
}

fn unresolved_grant(record: &Record) -> bool {
    matches!(record.phase, Phase::Granted) && record.release.is_none()
}

fn recorded_grant(record: &Record) -> bool {
    record.nonce.is_some()
        && matches!(
            record.phase,
            Phase::Granted | Phase::Exited { .. } | Phase::SpawnFailed(_) | Phase::Abandoned
        )
}

// Validate the full image before adopting receipts, repairing commits or starting
// the listener. Authentic pairs can drain even when current admission capacity is one.
fn recovery_records(storage: &Storage, ids: Vec<String>) -> io::Result<BTreeMap<String, Record>> {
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

fn interrupted_releases(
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

fn validate_release_grant(record: Option<&Record>, nonce: Option<[u8; 16]>) -> io::Result<()> {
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
pub fn retire_offline(storage: &Storage) -> io::Result<()> {
    storage.admission()?;
    if let Some(blocker) = retirement_blocker(storage, storage.boot_evidence().as_ref())? {
        return Err(io::Error::other(blocker));
    }
    storage.write_admission(Admission::Retiring)
}

#[cfg(any(target_os = "macos", test))]
fn retirement_blocker(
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

fn mark_finished(record: &mut Record, phase: Phase) -> u64 {
    let finished = now_ms();
    record
        .audit
        .as_mut()
        .expect("terminal transitions retain their audit")
        .finished_ms = Some(finished);
    record.phase = phase;
    record.boot = None;
    finished
}

#[cfg(test)]
mod admission_preview_tests;

#[cfg(test)]
mod first_grant_tests;

#[cfg(test)]
mod overlap_tests;

#[cfg(test)]
mod tests {
    use super::*;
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
