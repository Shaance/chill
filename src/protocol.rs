use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufRead, Read, Write},
    num::NonZeroU64,
    os::unix::net::UnixStream,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::AsRawFd;

const MAX_FRAME: u64 = 2 * 1024 * 1024;

pub fn check_id(id: &str) -> io::Result<()> {
    if id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Ok(());
    }
    Err(crate::invalid(
        "a job ID must be 32 lowercase hexadecimal characters",
    ))
}

#[derive(Serialize, Deserialize)]
pub struct Invocation {
    pub cwd: Vec<u8>,
    pub argv: Vec<Vec<u8>>,
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Invocation {
    pub fn validate(&mut self) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        if !std::path::Path::new(std::ffi::OsStr::from_bytes(&self.cwd)).is_absolute()
            || self.cwd.contains(&0)
            || self.argv.first().is_none_or(Vec::is_empty)
            || self.argv.iter().any(|arg| arg.contains(&0))
            || self.env.iter().any(|(name, value)| {
                name.is_empty() || name.contains(&0) || name.contains(&b'=') || value.contains(&0)
            })
        {
            return Err(crate::invalid(
                "invalid command, working directory or environment",
            ));
        }
        self.env.sort_unstable();
        if self
            .env
            .windows(2)
            .any(|entries| entries[0].0 == entries[1].0)
        {
            return Err(crate::invalid("duplicate environment name"));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Submit {
        id: String,
        invocation: Invocation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
    },
    Run {
        id: String,
        invocation: Invocation,
    },
    Active,
    Recent,
    Admission(Option<Admission>),
    #[cfg(target_os = "macos")]
    Retire,
    Observe {
        id: String,
        output: bool,
    },
    Cancel {
        id: String,
    },
    Release {
        id: String,
        offer: String,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Admission {
    Open,
    Paused,
    Retiring,
}

impl Admission {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Paused => "paused",
            Self::Retiring => "retiring",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Owner {
    Named(String),
    Caller(u32),
}

impl Owner {
    pub fn label(owner: Option<&Self>, id: &str, status: &Status) -> String {
        match owner {
            Some(Self::Named(label)) => format!("{label:?}"),
            Some(Self::Caller(pid)) if matches!(status, Status::Queued) => format!("caller:{pid}"),
            Some(Self::Caller(pid)) => format!("caller:{pid} caller_scope=provenance"),
            None => format!("key:{id}"),
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Outcome {
    Exit(i32),
    Signal(i32),
}

impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Self::Exit(code) => code,
            Self::Signal(signal) => 128 + signal,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Capture {
    Complete,
    Truncated,
    Incomplete,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum TermAttempt {
    // Old records captured the request without recording the kernel's answer.
    #[serde(rename = "term")]
    Unknown,
    #[serde(rename = "term_accepted")]
    Accepted,
    #[serde(rename = "term_no_signalable_member")]
    NoSignalableMember,
    #[serde(rename = "term_unavailable")]
    Unavailable,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Phase {
    Queued,
    Cancelled,
    OwnerDeparted,
    OwnerUnverified(i32),
    Granted,
    Exited {
        outcome: Outcome,
        truncated: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        incomplete: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_requested: Option<TermAttempt>,
    },
    SpawnFailed(i32),
    Abandoned,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Status {
    Queued,
    Cancelled,
    OwnerDeparted,
    OwnerUnverified(i32),
    CancellationPending,
    AcceptanceUnknown,
    Running {
        pid: u32,
    },
    Cancelling {
        pid: u32,
        signalled: bool,
    },
    SignalUnavailable {
        pid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_requested: Option<TermAttempt>,
    },
    LaunchUnknown,
    OwnerPending,
    CannotVerify,
    Exited {
        outcome: Outcome,
        capture: Capture,
        retained: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel_requested: Option<TermAttempt>,
    },
    SpawnFailed(i32),
    Abandoned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pressure {
    Normal,
    Warning,
    Critical,
    Unavailable,
}

impl Pressure {
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warning => "warning",
            Self::Critical => "critical",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Paging {
    Unavailable,
    NoBaseline,
    Stale,
    Rollback,
    Observed {
        window_start_mono_us: u64,
        window_us: u64,
        swap_in_pages: u64,
        swap_out_pages: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewVerdict {
    NotApplicable,
    Defer,
    InsufficientEvidence,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkloadMemory {
    Unknown,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct AdmissionPreview {
    pub pressure: Pressure,
    pub paging: Paging,
    pub verdict: PreviewVerdict,
    pub workload_memory: WorkloadMemory,
    pub sample_mono_us: Option<u64>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObservedMemory {
    DarwinWait4LeaderMaxRss { bytes: NonZeroU64 },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Audit {
    pub slot_occupied: bool,
    pub submitted_ms: u64,
    pub granted_ms: Option<u64>,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_preview: Option<AdmissionPreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_memory: Option<ObservedMemory>,
    #[serde(
        default,
        deserialize_with = "optional_diagnostic",
        skip_serializing_if = "Option::is_none"
    )]
    pub second_slot_advice: Option<SecondSlotAdvice>,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct WorkloadHistory {
    pub exited_zero: u8,
    pub failed: u8,
    pub aborted: u8,
    pub term_accepted: u8,
    pub rss_samples: u8,
    pub wall_samples: u8,
    pub peak_wait4_rss_bytes: Option<HistoryMeasurement>,
    pub max_recorded_wall_ms: Option<HistoryMeasurement>,
    pub latest_recorded_wall_ms: Option<HistoryMeasurement>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct HistoryMeasurement {
    pub value: u64,
    pub lower_bound: bool,
}

#[derive(Serialize, Deserialize)]
pub struct RecentJob {
    pub id: String,
    pub status: RecentStatus,
    pub audit: Option<Audit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_history: Option<WorkloadHistory>,
    pub slot_released: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub saving_result: bool,
}

#[derive(Serialize, Deserialize)]
pub enum RecentStatus {
    Job(Status),
    Exited {
        outcome: Outcome,
        cancel_requested: Option<TermAttempt>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Release {
    pub origin: ReleaseOrigin,
    pub released_ms: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ReleaseOrigin {
    VerifiedReboot,
    Operator { offer: String, peer_uid: u32 },
}

#[derive(Serialize, Deserialize)]
pub enum Recovery {
    Offer(String),
    Released(Box<Release>),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AdmissionWait {
    pub path: String,
    pub floor_bytes: NonZeroU64,
    pub checked_at_ms: u64,
    #[serde(flatten)]
    pub reason: AdmissionWaitReason,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum AdmissionWaitReason {
    BelowFloor { free_bytes: u64 },
    Unknown,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct OverlapWait {
    pub reason: OverlapWaitReason,
    pub checked_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondSlotAdvice {
    pub check: SecondSlotCheck,
    pub checked_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure: Option<Pressure>,
    #[serde(
        default,
        deserialize_with = "optional_diagnostic",
        skip_serializing_if = "Option::is_none"
    )]
    pub inputs: Option<SecondSlotInputs>,
}

fn optional_diagnostic<'de, D: serde::Deserializer<'de>, T: DeserializeOwned>(
    input: D,
) -> Result<Option<T>, D::Error> {
    // Advisory history must not make the authoritative attempt row unreadable.
    let raw = Option::<Box<serde_json::value::RawValue>>::deserialize(input)?;
    Ok(raw.and_then(|raw| serde_json::from_str(raw.get()).ok()))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondSlotInputs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paging: Option<PagingComparison>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<CpuComparison>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagingComparison {
    pub interval_us: u64,
    pub page_bytes: u32,
    pub swap_in_pages: u64,
    pub swap_out_pages: u64,
    pub max_swap_in_bytes_per_sec: u64,
    pub max_swap_out_bytes_per_sec: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuComparison {
    pub idle_ticks: u64,
    pub total_ticks: u64,
    pub min_idle_basis_points: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum SecondSlotCheck {
    Eligible,
    Deferred { reason: OverlapWaitReason },
    DiskBelowFloor,
    DiskUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapWaitReason {
    HolderNotRunning,
    IncumbentEstimateUnavailable,
    CandidateUnclassified,
    ReserveBudget,
    HostEvidenceUnavailable,
    Pressure,
    Paging,
    CpuEvidenceUnavailable,
    CpuHeadroom,
}

impl OverlapWaitReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::HolderNotRunning => "holder_not_running",
            Self::IncumbentEstimateUnavailable => "incumbent_estimate_unavailable",
            Self::CandidateUnclassified => "candidate_unclassified",
            Self::ReserveBudget => "reserve_budget",
            Self::HostEvidenceUnavailable => "host_evidence_unavailable",
            Self::Pressure => "pressure",
            Self::Paging => "paging",
            Self::CpuEvidenceUnavailable => "cpu_evidence_unavailable",
            Self::CpuHeadroom => "cpu_headroom",
        }
    }

    pub fn retry(self) -> &'static str {
        match self {
            Self::IncumbentEstimateUnavailable
            | Self::CandidateUnclassified
            | Self::ReserveBudget => "after-holder-change",
            Self::HolderNotRunning => "after-owner-update",
            _ => "on-next-sample",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    ConfirmCaller(String),
    Active(Vec<(String, Status, Option<Owner>)>),
    Recent(Vec<RecentJob>),
    Admission(Option<Admission>),
    Job {
        status: Status,
        // Keep OwnerPending on the wire so an older wait keeps polling.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        saving_result: bool,
        #[serde(default)]
        owner: Option<Owner>,
        lengths: Option<[u64; 2]>,
        audit: Option<Box<Audit>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery: Option<Recovery>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        admission_wait: Option<Box<AdmissionWait>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overlap_wait: Option<OverlapWait>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        critical_pressure_checked_at_ms: Option<u64>,
    },
    StaleRelease,
    Error(String),
}

pub fn send_frame(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    // Serialize completely before touching the socket, including on oversize submissions.
    let data = serde_json::to_vec(message)?;
    if data.len() as u64 >= MAX_FRAME {
        return Err(crate::invalid(
            "request exceeds the 2 MiB control-message limit",
        ));
    }
    writer.write_all(&data)?;
    writer.write_all(b"\n")
}

pub fn read_frame<T: DeserializeOwned>(reader: &mut impl BufRead) -> io::Result<T> {
    let mut frame = Vec::new();
    reader.take(MAX_FRAME).read_until(b'\n', &mut frame)?;
    if frame.last() != Some(&b'\n') {
        return Err(crate::invalid("incomplete or oversized control message"));
    }
    Ok(serde_json::from_slice(&frame)?)
}

pub fn peer_credentials(stream: &UnixStream) -> io::Result<(Option<u32>, i32)> {
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: live socket fd and two valid writable pointers.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((Some(uid), 0))
    }
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        socket_option(stream, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut cred)?;
        Ok((Some(cred.uid), cred.pid))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = stream;
        Ok((None, 0))
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn socket_option<T>(
    stream: &UnixStream,
    level: i32,
    option: i32,
    value: &mut T,
) -> io::Result<()> {
    let size = size_of::<T>() as libc::socklen_t;
    let mut len = size;
    // SAFETY: the buffer is writable for len bytes. Callers use only integer C layouts.
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            (value as *mut T).cast(),
            &mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if len != size {
        return Err(io::Error::other("unexpected socket credential size"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn job_reply_omits_missing_disk_wait_and_unknown_free_bytes() {
        let mut frame = json!({"Job": {
            "status": "Queued", "owner": null, "lengths": null, "audit": null
        }});
        let reply: Reply = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(reply).unwrap(), frame);
        frame["Job"]["admission_wait"] = json!({
            "reason": "unknown", "path": "/build-volume", "floor_bytes": 1,
            "checked_at_ms": 12
        });
        let reply: Reply = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(reply).unwrap(), frame);
        frame["Job"]["admission_wait"]["reason"] = json!("below_floor");
        frame["Job"]["admission_wait"]["free_bytes"] = json!(0);
        let reply: Reply = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(reply).unwrap(), frame);
        frame["Job"]
            .as_object_mut()
            .unwrap()
            .remove("admission_wait");
        frame["Job"]["overlap_wait"] = json!({"reason": "cpu_headroom", "checked_at_ms": 15});
        let reply: Reply = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(reply).unwrap(), frame);
    }

    #[test]
    fn first_grant_pressure_status_preserves_legacy_queued_reply() {
        #[derive(Deserialize)]
        enum LegacyReply {
            Job {
                status: Status,
                admission_wait: Option<Box<AdmissionWait>>,
            },
        }

        let frame = json!({"Job": {
            "status": "Queued", "owner": null, "lengths": null, "audit": null,
            "critical_pressure_checked_at_ms": 31
        }});
        let reply: Reply = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(reply).unwrap(), frame);
        let LegacyReply::Job {
            status,
            admission_wait,
        } = serde_json::from_value(frame).unwrap();
        assert!(matches!(status, Status::Queued) && admission_wait.is_none());
    }

    #[test]
    fn recovery_reply_keeps_legacy_json_and_full_width_preview_duration() {
        let plain = json!({
            "Job": {
                "status": "LaunchUnknown",
                "owner": null,
                "lengths": null,
                "audit": {
                    "slot_occupied": true,
                    "submitted_ms": 1,
                    "granted_ms": 2,
                    "started_ms": null,
                    "finished_ms": null
                }
            }
        });
        let mut observed = plain.clone();
        observed["Job"]["audit"]["admission_preview"] = json!({
            "pressure": "warning",
            "paging": {
                "state": "observed",
                "window_start_mono_us": 1,
                "window_us": u64::from(u32::MAX) + 1,
                "swap_in_pages": 2,
                "swap_out_pages": 3
            },
            "verdict": "defer",
            "workload_memory": "unknown",
            "sample_mono_us": 4
        });
        let mut advised = observed.clone();
        advised["Job"]["audit"]["second_slot_advice"] = json!({
            "check": {"decision": "eligible"},
            "checked_at_ms": 12,
            "inputs": {"cpu": {"idle_ticks": 5, "total_ticks": 10, "min_idle_basis_points": 5000}}
        });
        let malformed = serde_json::to_string(&advised)
            .unwrap()
            .replace(r#""idle_ticks":5"#, r#""idle_ticks":1e9999"#);
        let reply: Reply = serde_json::from_str(&malformed).unwrap();
        let mut without_inputs = advised.clone();
        without_inputs["Job"]["audit"]["second_slot_advice"]
            .as_object_mut()
            .unwrap()
            .remove("inputs");
        assert_eq!(serde_json::to_value(reply).unwrap(), without_inputs);
        let released = json!({"Released": {"origin": "VerifiedReboot", "released_ms": u64::MAX}});
        let offer = json!({"Offer": "a".repeat(32)});
        for frame in [plain, observed, advised] {
            for recovery in [
                None,
                Some(Value::Null),
                Some(offer.clone()),
                Some(released.clone()),
            ] {
                let mut input = frame.clone();
                if let Some(value) = &recovery {
                    input["Job"]["recovery"] = value.clone();
                }
                let reply: Reply =
                    serde_json::from_slice(&serde_json::to_vec(&input).unwrap()).unwrap();
                let mut expected = frame.clone();
                if let Some(value) = recovery.filter(|value| !value.is_null()) {
                    expected["Job"]["recovery"] = value;
                }
                assert_eq!(serde_json::to_value(reply).unwrap(), expected);
            }
        }
    }
}
