use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufRead, Read, Write},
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

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Audit {
    pub slot_occupied: bool,
    pub submitted_ms: u64,
    pub granted_ms: Option<u64>,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct RecentJob {
    pub id: String,
    pub status: RecentStatus,
    pub audit: Option<Audit>,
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
    Released(Release),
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
        audit: Option<Audit>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery: Option<Recovery>,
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
