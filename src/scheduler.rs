use std::{
    collections::{HashSet, VecDeque},
    fs::File,
    io::{self, Write},
    process::Child,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
    time::{Duration, Instant},
};

use crate::{
    caller::Caller,
    disk_admission::DiskAdmission,
    execution::{
        attempt_owner::{self, Control},
        now_ms,
    },
    history::History,
    protocol::{
        Admission, Audit, Capture, Invocation, Owner, Phase, RecentJob, RecentStatus, Recovery,
        Release, ReleaseOrigin, Reply, Request, Status, check_id,
    },
    recovery::BootEvidence,
    storage::{Record, Storage, random},
};

mod holder;
use holder::{Holder, HolderState, Observation};

const OWNER_POLL: Duration = Duration::from_millis(100);
const MAX_QUEUED: usize = 32;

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

pub type Mail = (Request, Option<u32>, Option<Caller>, Sender<Response>);

struct Queued {
    id: String,
    record: Record,
    invocation: Invocation,
    caller: Option<Caller>,
}

enum LateReceipt {
    Adopted,
    Absent,
    Unreadable,
}

pub struct Scheduler {
    storage: Storage,
    admission: Option<Admission>,
    waiting: VecDeque<Queued>,
    cancellation_pending: HashSet<String>,
    holder: Option<Holder>,
    owners: Vec<Child>,
    boot: Option<BootEvidence>,
    history: History,
    disk_admission: DiskAdmission,
}

impl Scheduler {
    pub fn replay(storage: Storage, boot: Option<BootEvidence>) -> io::Result<Self> {
        let admission = storage.admission()?;
        let disk_admission = DiskAdmission::load(storage.root())?;
        let interrupted = storage.release_intent()?;
        if let Some(id) = &interrupted {
            let record = storage
                .read(id)?
                .ok_or_else(|| io::Error::other("release intent has no launch grant"))?;
            if record.release.is_some()
                || (record.nonce.is_some() && !matches!(record.phase, Phase::Granted))
            {
                storage.write(id, &record)?;
                storage.clear_release_intent();
            }
        }
        let mut scheduler = Self {
            storage,
            admission: Some(admission),
            holder: None,
            boot,
            waiting: VecDeque::new(),
            cancellation_pending: HashSet::new(),
            owners: Vec::new(),
            history: History::default(),
            disk_admission,
        };
        let mut held = None;
        for id in scheduler.storage.ids()? {
            let mut record = scheduler
                .storage
                .read(&id)?
                .ok_or_else(|| io::Error::other("missing job record"))?;
            if record.release.is_some() {
                scheduler.settle_released(id, &mut record)?;
                continue;
            }
            match record.phase {
                Phase::Queued => scheduler.finish(id, record, Phase::Abandoned)?,
                Phase::Granted => {
                    if held.replace((id, record)).is_some() {
                        return Err(io::Error::other(
                            "state contains multiple unresolved launches",
                        ));
                    }
                }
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
        if let Some((id, mut record)) = held {
            let observation =
                holder::observe(&scheduler.storage, &id, &record, Control::Status, None);
            if let Observation::Receipt(result) = observation {
                scheduler.accept_receipt(&id, &mut record, result)?;
                if interrupted.as_ref() == Some(&id) {
                    scheduler.storage.clear_release_intent();
                }
            } else if matches!(observation, Observation::Unavailable(_))
                && interrupted.as_ref() != Some(&id)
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
                scheduler.storage.write_release_intent(&id)?;
                scheduler.storage.write(&id, &record)?;
                scheduler.storage.clear_release_intent();
                scheduler.settle_released(id, &mut record)?;
            } else {
                let mut hold = Holder::new(id);
                Self::remember_contact(&mut hold, &record, observation)?;
                scheduler.holder = Some(hold);
            }
        }
        // Make visible state renames durable before accepting clients.
        scheduler.storage.sync_directory()?;
        Ok(scheduler)
    }

    pub fn run(&mut self, inbox: Receiver<Mail>) -> io::Result<()> {
        loop {
            self.advance()?;
            let mut timeout = self.disk_admission.retry_in();
            if !self.owners.is_empty()
                || self
                    .holder
                    .as_ref()
                    .is_some_and(|hold| hold.next_probe.is_some())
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
            let (request, peer_uid, caller, reply) = message;
            let response = self
                .handle(request, peer_uid, caller)
                .unwrap_or_else(|error| Response::error(format!("request failed: {error}")));
            let _ = reply.send(response);
        }
    }

    fn handle(
        &mut self,
        request: Request,
        peer_uid: Option<u32>,
        caller: Option<Caller>,
    ) -> io::Result<Response> {
        match request {
            Request::Submit {
                id,
                invocation,
                owner,
            } => self.submit(id, invocation, owner, None),
            Request::Run { id, invocation } => {
                let caller = caller.expect("ingress verifies the caller before forwarding run");
                self.submit(id, invocation, None, Some(caller))
            }
            Request::Active => {
                let mut jobs = Vec::new();
                if let Some(hold) = &self.holder {
                    let record = self
                        .storage
                        .read(&hold.id)?
                        .ok_or_else(|| io::Error::other("missing held grant"))?;
                    jobs.push((hold.id.clone(), hold.state.status(), record.owner));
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
                if self.holder.as_ref().is_some_and(|hold| {
                    hold.id == id && matches!(hold.state.status(), Status::OwnerPending)
                }) {
                    self.refresh_holder(Control::Status)?;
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
        if self.holder.is_some() || !self.waiting.is_empty() || !self.owners.is_empty() {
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
        mut invocation: Invocation,
        label: Option<String>,
        caller: Option<Caller>,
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
        if let Some(Holder {
            id: blocker,
            offer: Some(_),
            ..
        }) = &self.holder
        {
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
            audit: Some(Audit {
                slot_occupied: self.holder.is_some(),
                submitted_ms: now_ms(),
                granted_ms: None,
                started_ms: None,
                finished_ms: None,
            }),
        };
        self.storage
            .write(&id, &record)
            .map_err(|error| io::Error::other(format!("could not confirm acceptance: {error}")))?;
        self.waiting.push_back(Queued {
            id,
            record,
            invocation,
            caller,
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
        let matches = |hold: &Holder| hold.id == id && hold.offer.as_deref() == Some(&offer);
        let matches_hold = self.holder.as_ref().is_some_and(matches);
        if matches_hold && record.release.is_none() {
            self.refresh_holder(Control::Status)?;
            if !self.holder.as_ref().is_some_and(matches) {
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
                self.storage.write_release_intent(&id)?;
                released_ms
            }
            _ => return Ok(stale),
        };
        if matches_hold {
            // A visible release can still be awaiting durability. Write the same decision again.
            self.storage.write(&id, &record)?;
            self.storage.clear_release_intent();
            self.holder = None;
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
        if self.holder.as_ref().is_some_and(|hold| hold.id == id) {
            self.refresh_holder(Control::Cancel)?;
        }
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
            self.waiting.remove(index);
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
        if let Some(hold) = &self.holder {
            let record = self
                .storage
                .read(&hold.id)?
                .ok_or_else(|| io::Error::other("missing held grant"))?;
            jobs.push(RecentJob {
                id: hold.id.clone(),
                status: RecentStatus::Job(hold.state.status()),
                audit: record.audit,
                slot_released: false,
                saving_result: hold.state.saving_result(),
            });
        }
        jobs.extend(self.waiting.iter().map(|job| RecentJob {
            id: job.id.clone(),
            status: RecentStatus::Job(Status::Queued),
            audit: job.record.audit,
            slot_released: false,
            saving_result: false,
        }));
        for id in self.history.newest_first() {
            let record = self
                .storage
                .read(id)?
                .ok_or_else(|| io::Error::other("missing retained job"))?;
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
                slot_released: record.release.is_some(),
                saving_result: false,
            });
        }
        Ok(Response {
            reply: Reply::Recent(jobs),
            output: None,
        })
    }

    fn response(&self, id: &str, record: &Record, fetch: bool) -> io::Result<Response> {
        let mut output = None;
        let cancellation_pending = self.cancellation_pending.contains(id);
        let holder = self.holder.as_ref().filter(|hold| hold.id == id);
        let recovery = match &self.holder {
            Some(Holder {
                id: held,
                offer: Some(offer),
                ..
            }) if held == id => Some(Recovery::Offer(offer.clone())),
            _ => record.release.clone().map(Recovery::Released),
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
        Ok(Response {
            reply: Reply::Job {
                status,
                saving_result: matches!(status, Status::OwnerPending)
                    && holder.is_some_and(|hold| hold.state.saving_result()),
                owner: record.owner.clone(),
                lengths,
                recovery,
                audit: if cancellation_pending {
                    None
                } else {
                    record.audit
                },
                admission_wait: if matches!(status, Status::Queued) {
                    self.disk_admission.wait_for(id).cloned().map(Box::new)
                } else {
                    None
                },
            },
            output,
        })
    }

    fn advance(&mut self) -> io::Result<()> {
        self.owners.retain_mut(|child| match child.try_wait() {
            Ok(None) => true,
            Err(error) => error.kind() == io::ErrorKind::Interrupted,
            Ok(Some(_)) => false,
        });
        if self
            .holder
            .as_ref()
            .and_then(|hold| hold.next_probe)
            .is_some_and(|when| when <= Instant::now())
        {
            self.refresh_holder(Control::Status)?;
        }
        if self.holder.is_some() {
            self.disk_admission.clear();
            return Ok(());
        }

        while let Some(head) = self.waiting.front() {
            let disk_allows = self.disk_admission.allows(&head.id);
            // Check a keyless caller after the filesystem read and before claiming a permit.
            let withdrawal = match head.caller.as_ref().map(Caller::departed) {
                None | Some(Ok(false)) => None,
                Some(Ok(true)) => Some(Phase::OwnerDeparted),
                Some(Err(error)) => Some(Phase::OwnerUnverified(
                    error.raw_os_error().unwrap_or(libc::EIO),
                )),
            };
            if !disk_allows && withdrawal.is_none() {
                return Ok(());
            }
            self.disk_admission.clear();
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
            let permit = self
                .storage
                .grant(&id, &mut record, now_ms(), self.boot.as_ref())?;
            self.holder = Some(Holder::new(id.clone()));
            let handoff = std::env::current_exe().and_then(|binary| {
                attempt_owner::start(&binary, self.storage.root(), permit, invocation)
            });
            let (child, ready) = match handoff {
                Ok(handoff) => handoff,
                Err(error) => {
                    // The outer error precedes transmission of the private grant.
                    let errno = error.raw_os_error().unwrap_or(libc::EIO);
                    self.finish(id, record, Phase::SpawnFailed(errno))?;
                    self.holder = None;
                    continue;
                }
            };
            self.owners.push(child);
            if let Ok(ready) = ready {
                // Ambiguous delivery stays held until exact owner evidence arrives.
                let startup = ready.go().ok();
                self.holder
                    .as_mut()
                    .expect("this grant has a holder")
                    .startup = startup;
            }
            break;
        }
        self.disk_admission.clear();
        Ok(())
    }

    fn refresh_holder(&mut self, control: Control) -> io::Result<()> {
        let Some(hold) = self.holder.as_mut() else {
            return Ok(());
        };
        let mut record = self
            .storage
            .read(&hold.id)?
            .ok_or_else(|| io::Error::other("missing held grant"))?;
        // A failed release write can leave a visible decision. Its original
        // offer stays pinned until that exact decision is made durable.
        if record.release.is_some() {
            hold.next_probe = None;
            return Ok(());
        }
        let observation = holder::observe(
            &self.storage,
            &hold.id,
            &record,
            control,
            Some(&mut hold.startup),
        );
        if let Observation::Receipt(result) = observation {
            let id = hold.id.clone();
            self.accept_receipt(&id, &mut record, result)?;
            if self.storage.release_intent()?.as_ref() == Some(&id) {
                self.storage.clear_release_intent();
            }
            self.holder = None;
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
                self.storage.write(&hold.id, &record)?;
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
        if !self.holder.as_ref().is_some_and(|hold| hold.id == id)
            && matches!(
                self.accept_late_receipt(id, &mut record)?,
                LateReceipt::Adopted
            )
        {
            self.restore_receipt_history(id, &record);
        }
        Ok(Some(record))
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
    for id in storage.ids()? {
        let record = storage
            .read(&id)?
            .ok_or_else(|| io::Error::other("missing job record"))?;
        if matches!(record.phase, Phase::Queued) {
            return Ok(Some(format!(
                "service is not idle; queued job {id} needs recovery"
            )));
        }
        if matches!(record.phase, Phase::Granted)
            && !boot
                .zip(record.boot.as_ref())
                .is_some_and(|(current, original)| current.verifies_reboot(original))
            && !holder::has_terminal_receipt(storage, &id, &record)?
        {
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
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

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
        assert_eq!(
            scheduler.holder.as_ref().map(|hold| hold.id.as_str()),
            Some(id.as_str())
        );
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
        assert!(
            retirement_blocker(&storage, Some(&rebooted))
                .unwrap()
                .is_some_and(|message| message.contains("unresolved execution owner"))
        );
    }

    #[test]
    fn replay_releases_only_a_verified_new_boot_of_the_original_host() {
        let original = BootEvidence::new(&[7; 32], b"host", b"first boot");
        let new_boot = BootEvidence::new(&[7; 32], b"host", b"second boot");
        let wrong_host = BootEvidence::new(&[7; 32], b"other host", b"second boot");
        for (saved, observed, interrupted, verified) in [
            (Some(&original), Some(&original), false, false),
            (Some(&original), Some(&wrong_host), false, false),
            (Some(&original), None, false, false),
            (None, Some(&new_boot), false, false),
            (Some(&original), Some(&new_boot), false, true),
            (Some(&original), Some(&new_boot), true, false),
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
                }),
                boot: None,
                release: None,
                release_boot: None,
                nonce: None,
            };
            let _unconsumed = storage.grant(&a, &mut record, 2, saved).unwrap();
            if interrupted {
                storage.write_release_intent(&a).unwrap();
            }
            let before = fs::read(root.path().join(format!("{a}.json"))).unwrap();
            let mut scheduler = Scheduler::replay(storage, observed.cloned()).unwrap();
            let retry = scheduler
                .submit(a.clone(), invocation(), None, None)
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
            scheduler
                .handle(Request::Admission(Some(Admission::Paused)), None, None)
                .unwrap();
            let retired = scheduler.retire().unwrap();
            if verified {
                assert!(matches!(
                    retired.reply,
                    Reply::Admission(Some(Admission::Retiring))
                ));
                assert!(matches!(
                    scheduler
                        .handle(Request::Admission(Some(Admission::Open)), None, None)
                        .unwrap()
                        .reply,
                    Reply::Error(_)
                ));
                // The CLI restores Paused under exclusive storage ownership
                // only after bootout. Exercise the resulting ordinary resume.
                scheduler.change_admission(Some(Admission::Paused)).unwrap();
                let resumed = scheduler
                    .handle(Request::Admission(Some(Admission::Open)), None, None)
                    .unwrap();
                assert!(matches!(
                    resumed.reply,
                    Reply::Admission(Some(Admission::Open))
                ));
            } else {
                assert!(matches!(retired.reply, Reply::Error(_)));
                scheduler
                    .handle(Request::Admission(Some(Admission::Open)), None, None)
                    .unwrap();
            }
            assert_eq!(fs::read(record_path).unwrap(), before_retire);
            let next = scheduler.submit(b, invocation(), None, None).unwrap();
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
