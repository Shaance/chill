use std::{
    io,
    os::unix::process::ExitStatusExt,
    process::Child,
    ptr,
    time::{Duration, Instant},
};

use crate::protocol::{ObservedMemory, Outcome, Status, TermAttempt};

#[cfg(target_os = "linux")]
#[path = "owned_group/linux.rs"]
mod linux;

pub(super) struct OwnedGroup {
    pgid: libc::pid_t,
    leader: Leader,
    term: Option<TermAttempt>,
    next_scan: Instant,
}

enum Leader {
    Owned(Child),
    Reaped(ReapedLeader),
    Lost,
}

#[derive(Clone, Copy)]
pub(super) struct ReapedLeader {
    pub(super) outcome: Outcome,
    pub(super) observed_memory: Option<ObservedMemory>,
}

impl OwnedGroup {
    pub(super) fn new(child: Child) -> Self {
        let pgid = child.id().try_into().expect("Unix PIDs fit in pid_t");
        assert!(pgid > 1, "a spawned child has a private group ID above 1");
        Self {
            pgid,
            leader: Leader::Owned(child),
            term: None,
            next_scan: Instant::now(),
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn observation_group(&self) -> Option<libc::pid_t> {
        // This owner is the sole reaper. While it still owns the unreaped
        // child, the kernel cannot reuse the leader PID or private PGID.
        matches!(&self.leader, Leader::Owned(_)).then_some(self.pgid)
    }

    pub(super) fn status(&self) -> Status {
        let pid = self.pgid as u32;
        match (&self.leader, self.term) {
            (Leader::Owned(_), None) => Status::Running { pid },
            (Leader::Owned(_), Some(TermAttempt::Accepted | TermAttempt::NoSignalableMember)) => {
                Status::Cancelling {
                    pid,
                    signalled: matches!(self.term, Some(TermAttempt::Accepted)),
                }
            }
            _ => Status::SignalUnavailable {
                pid,
                cancel_requested: self.term,
            },
        }
    }

    pub(super) fn cancel(&mut self) {
        if self.term.is_some() {
            return;
        }
        self.term = Some(match &self.leader {
            Leader::Owned(child) => match observe_exit(child) {
                Ok(_) => signal_term(child),
                Err(error) => {
                    self.lose_leader(error);
                    TermAttempt::Unavailable
                }
            },
            _ => TermAttempt::Unavailable,
        });
    }

    pub(super) fn term_attempt(&self) -> Option<TermAttempt> {
        self.term
    }

    pub(super) fn finished(&mut self) -> Option<ReapedLeader> {
        if let Leader::Owned(child) = &mut self.leader {
            if Instant::now() < self.next_scan {
                return None;
            }
            match observe_exit(child) {
                Ok(false) => return None,
                Ok(true) => {}
                Err(error) => {
                    self.lose_leader(error);
                    return None;
                }
            }
            // Inventory runs only after pipe capture and leader exit. A held group
            // can wait indefinitely without an inventory on every scheduler tick.
            self.next_scan = Instant::now() + Duration::from_millis(200);
            // This inventory only decides when to give up the signalable pin.
            // Capture drain and a kernel group lookup are the release gates.
            if !leader_only(self.pgid) {
                return None;
            }
            let reaped = match reap(child) {
                Ok(Some(reaped)) => reaped,
                Ok(None) => return None,
                Err(error) => {
                    self.lose_leader(error);
                    return None;
                }
            };
            self.leader = Leader::Reaped(reaped);
            if !group_absent(self.pgid) {
                eprintln!(
                    "chill: group {} absence unconfirmed after leader reap; signal unavailable",
                    self.pgid
                );
                return None;
            }
            return Some(reaped);
        }
        match self.leader {
            Leader::Reaped(reaped) if group_absent(self.pgid) => Some(reaped),
            _ => None,
        }
    }

    fn lose_leader(&mut self, error: io::Error) {
        self.leader = Leader::Lost;
        eprintln!(
            "chill: lost wait ownership for group {}: {error}; slot held",
            self.pgid
        );
    }
}

pub(super) fn require_waitable_children() -> io::Result<()> {
    // SAFETY: a null action queries SIGCHLD into a valid writable sigaction.
    let action = unsafe {
        let mut action = std::mem::zeroed::<libc::sigaction>();
        if libc::sigaction(libc::SIGCHLD, ptr::null(), &mut action) != 0 {
            return Err(io::Error::last_os_error());
        }
        action
    };
    // The process holding the Child is its sole reaper and keeps this disposition.
    if action.sa_sigaction == libc::SIG_IGN || action.sa_flags & libc::SA_NOCLDWAIT != 0 {
        return Err(io::Error::other("SIGCHLD disposition auto-reaps children"));
    }
    Ok(())
}

fn observe_exit(child: &Child) -> io::Result<bool> {
    // SAFETY: P_PID selects our one child; WNOWAIT retains its wait status.
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        let pid = child.id();
        loop {
            if libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            ) == 0
            {
                return match info.si_pid() as u32 {
                    0 => Ok(false),
                    observed if observed == pid => Ok(matches!(
                        info.si_code,
                        libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
                    )),
                    _ => Err(io::Error::other("waitid returned an unexpected child")),
                };
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

fn reap(child: &mut Child) -> io::Result<Option<ReapedLeader>> {
    #[cfg(target_os = "macos")]
    let waited = wait4(child)?;
    #[cfg(not(target_os = "macos"))]
    let waited = child.try_wait()?.map(|status| (status, None));

    let Some((status, observed_memory)) = waited else {
        return Ok(None);
    };
    let outcome = match (status.code(), status.signal()) {
        (Some(code), _) => Outcome::Exit(code),
        (_, Some(signal)) => Outcome::Signal(signal),
        _ => return Err(io::Error::other("wait returned a nonterminal status")),
    };
    Ok(Some(ReapedLeader {
        outcome,
        observed_memory,
    }))
}

#[cfg(target_os = "macos")]
fn wait4(child: &Child) -> io::Result<Option<(std::process::ExitStatus, Option<ObservedMemory>)>> {
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    // SAFETY: rusage contains integer fields and zeroed is valid.
    let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
    loop {
        // SAFETY: this owner is the sole reaper of the exact live or zombie Child.
        // Both output pointers are valid and writable. A positive return consumes
        // the pin, and the caller replaces Leader::Owned before serving controls.
        let waited = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
        match waited {
            0 => return Ok(None),
            waited if waited == pid => {
                let bytes = u64::try_from(usage.ru_maxrss)
                    .ok()
                    .and_then(std::num::NonZeroU64::new);
                let observed_memory =
                    bytes.map(|bytes| ObservedMemory::DarwinWait4LeaderMaxRss { bytes });
                return Ok(Some((
                    std::process::ExitStatus::from_raw(status),
                    observed_memory,
                )));
            }
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => return Err(io::Error::other("wait4 returned an unexpected child")),
        }
    }
}

fn signal_term(child: &Child) -> TermAttempt {
    let pgid = child.id() as libc::pid_t;
    // SAFETY: the caller just verified the wait relationship without reaping.
    // Only the process holding the Child can reap it, which pins the private PGID.
    if unsafe { libc::kill(-pgid, libc::SIGTERM) } == 0 {
        return TermAttempt::Accepted;
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::EPERM | libc::ESRCH) => TermAttempt::NoSignalableMember,
        _ => TermAttempt::Unavailable,
    }
}

fn group_absent(pgid: libc::pid_t) -> bool {
    // SAFETY: signal 0 is a non-destructive kernel group lookup, even after reap.
    (unsafe { libc::kill(-pgid, 0) == -1 })
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "macos")]
fn leader_only(pgid: libc::pid_t) -> bool {
    // Two slots distinguish a singleton from any larger group. XNU lists live
    // and zombie members under proc_list_lock. The wrapper returns 0 on error.
    let mut members = [0 as libc::pid_t; 2];
    // SAFETY: the buffer holds two pid_t entries, and its size is passed in bytes.
    let count = unsafe {
        libc::proc_listpgrppids(
            pgid,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as libc::c_int,
        )
    };
    count == 1 && members[0] == pgid
}

#[cfg(target_os = "linux")]
use linux::leader_only;

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::{os::unix::process::CommandExt, process::Command};

    #[test]
    fn a_consumed_leader_cannot_yield_an_outcome_or_signal_capability() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 23"])
            .process_group(0)
            .spawn()
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(23));
        assert_eq!(
            wait4(&child).err().unwrap().raw_os_error(),
            Some(libc::ECHILD)
        );
        let mut group = OwnedGroup::new(child);
        assert!(group.finished().is_none());
        assert!(matches!(group.leader, Leader::Lost));
        group.cancel();
        assert!(matches!(
            group.term_attempt(),
            Some(TermAttempt::Unavailable)
        ));
    }
}
