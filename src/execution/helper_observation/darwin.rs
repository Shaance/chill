use std::{
    io,
    mem::{MaybeUninit, size_of, size_of_val},
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    thread,
    time::{Duration, Instant},
};

use super::{BirthIdentity, MAX_HELPERS, ObservedHelpers};
use crate::recovery::BootEvidence;

const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

pub struct Sampler {
    requests: SyncSender<libc::pid_t>,
    completed: Receiver<Sample>,
    next_sample: Instant,
    boot: BootEvidence,
    recorded: Option<Sample>,
}

impl Sampler {
    pub fn new(boot: BootEvidence) -> Option<Self> {
        let (requests, work) = sync_channel(0);
        let (results, completed) = sync_channel(1);
        // Each attempt has one detached worker, with no queue of scans. Only
        // the worker can wait for a request or for room to deliver a result.
        drop(
            thread::Builder::new()
                .spawn(move || {
                    let mut recorded = Sample::default();
                    while let Ok(pgid) = work.recv() {
                        if let Some(sample) = sample_group(pgid) {
                            recorded.merge(sample);
                            if results.send(recorded.clone()).is_err() {
                                break;
                            }
                        }
                    }
                })
                .ok()?,
        );
        Some(Self {
            requests,
            completed,
            next_sample: Instant::now(),
            boot,
            recorded: None,
        })
    }

    // The owner calls this only while the same child still pins the PGID.
    // A scan can outlast that pin, so finish never drains the result channel.
    pub fn poll(&mut self, pgid: libc::pid_t) {
        if let Ok(sample) = self.completed.try_recv() {
            self.recorded = Some(sample);
        }
        let now = Instant::now();
        if now >= self.next_sample && self.requests.try_send(pgid).is_ok() {
            self.next_sample = now + SAMPLE_INTERVAL;
        }
    }

    pub fn finish(self) -> Option<ObservedHelpers> {
        let sample = self.recorded?;
        Some(ObservedHelpers {
            boot: self.boot,
            truncated: sample.truncated,
            ids: sample.ids,
        })
    }
}

#[derive(Clone, Default)]
struct Sample {
    truncated: bool,
    ids: Vec<BirthIdentity>,
}

impl Sample {
    fn merge(&mut self, sample: Self) {
        self.truncated |= sample.truncated;
        for identity in sample.ids {
            if self.ids.contains(&identity) {
                continue;
            }
            if self.ids.len() == MAX_HELPERS {
                self.truncated = true;
                break;
            }
            self.ids.push(identity);
        }
    }
}

fn sample_group(pgid: libc::pid_t) -> Option<Sample> {
    let mut members = [0; MAX_HELPERS];
    // SAFETY: members is a writable pid_t buffer of the stated size.
    let count = unsafe {
        libc::proc_listpgrppids(
            pgid,
            members.as_mut_ptr().cast(),
            size_of_val(&members) as libc::c_int,
        )
    };
    if count <= 0 {
        return None;
    }
    let members = &members[..(count as usize).min(members.len())];
    let ids = members
        .iter()
        .filter(|&&pid| pid != pgid)
        .filter_map(|&pid| bsd_info(pid).ok())
        .filter(|member| member.group == pgid as u32)
        .map(|member| member.identity)
        .collect();
    Some(Sample {
        // A full buffer is indistinguishable from an incomplete enumeration.
        truncated: members.len() == MAX_HELPERS,
        ids,
    })
}

struct BsdInfo {
    identity: BirthIdentity,
    group: u32,
    zombie: bool,
}

pub enum Liveness {
    Alive {
        physical_footprint_bytes: Option<u64>,
    },
    Zombie,
    Gone,
    PidReused,
    Inaccessible,
    Unknown,
}

fn bsd_info(pid: libc::pid_t) -> Result<BsdInfo, Liveness> {
    if pid <= 1 {
        return Err(Liveness::Unknown);
    }
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info can hold one complete proc_bsdinfo. A nonzero arg includes
    // zombies, whose birth still identifies the same process generation.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            1,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return Err(match (read, io::Error::last_os_error().raw_os_error()) {
            (0, Some(libc::ESRCH)) => Liveness::Gone,
            (0, Some(libc::EPERM | libc::EACCES)) => Liveness::Inaccessible,
            _ => Liveness::Unknown,
        });
    }
    // SAFETY: the syscall reported writing the complete structure.
    let info = unsafe { info.assume_init() };
    let identity = BirthIdentity {
        pid,
        start_tvsec: info.pbi_start_tvsec,
        start_tvusec: info.pbi_start_tvusec,
    };
    if info.pbi_pid != pid as u32 || !identity.is_valid() {
        return Err(Liveness::Unknown);
    }
    Ok(BsdInfo {
        identity,
        group: info.pbi_pgid,
        zombie: info.pbi_status == libc::SZOMB,
    })
}

fn same_live_birth(identity: BirthIdentity) -> Result<(), Liveness> {
    let info = bsd_info(identity.pid)?;
    if info.identity != identity {
        return Err(Liveness::PidReused);
    }
    if info.zombie {
        return Err(Liveness::Zombie);
    }
    Ok(())
}

pub fn recheck(identity: BirthIdentity) -> Liveness {
    if let Err(state) = same_live_birth(identity) {
        return state;
    }
    let mut usage = MaybeUninit::<libc::rusage_info_v0>::uninit();
    // SAFETY: the pinned flavor writes exactly one rusage_info_v0 on success.
    let read = unsafe {
        libc::proc_pid_rusage(
            identity.pid,
            libc::RUSAGE_INFO_V0,
            usage.as_mut_ptr().cast(),
        )
    };
    let physical_footprint_bytes = (read == 0)
        .then(|| {
            // SAFETY: the syscall succeeded and initialized the selected flavor.
            unsafe { usage.assume_init() }
        })
        .filter(|usage| usage.ri_proc_start_abstime != 0 && usage.ri_proc_exit_abstime == 0)
        .map(|usage| usage.ri_phys_footprint);
    // The footprint read was by PID, so confirm the same generation afterward too.
    match same_live_birth(identity) {
        Ok(()) => Liveness::Alive {
            physical_footprint_bytes,
        },
        Err(state) => state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_identity_rechecks_the_current_generation() {
        let pid = std::process::id().try_into().unwrap();
        let birth = bsd_info(pid).ok().unwrap().identity;
        assert_eq!(birth.pid, pid);
        assert!(matches!(recheck(birth), Liveness::Alive { .. }));
    }

    #[test]
    fn no_group_sample_is_distinct_from_a_sample_with_only_the_leader() {
        let sampler = || {
            let (requests, _) = sync_channel(0);
            let (results, completed) = sync_channel(1);
            (
                Sampler {
                    requests,
                    completed,
                    next_sample: Instant::now(),
                    boot: BootEvidence::new(&[7; 32], b"fixture host", b"fixture boot"),
                    recorded: None,
                },
                results,
            )
        };
        let (uncollected, late) = sampler();
        let (mut collected, ready) = sampler();
        for sender in [late, ready] {
            assert!(sender.try_send(Sample::default()).is_ok());
        }
        assert!(uncollected.finish().is_none());

        collected.poll(23);
        let observed = collected.finish().expect("singleton group was observed");
        assert!(observed.ids.is_empty());
        assert!(!observed.truncated);
    }
}
