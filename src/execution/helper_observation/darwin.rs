use std::{
    io,
    mem::{MaybeUninit, size_of, size_of_val},
    time::{Duration, Instant},
};

use super::{BirthIdentity, MAX_HELPERS, ObservedHelpers};
use crate::{execution::Running, recovery::BootEvidence};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

pub struct Sampler {
    next_sample: Instant,
    sampled_group: bool,
    recorded: ObservedHelpers,
}

impl Sampler {
    pub fn new(boot: BootEvidence) -> Self {
        Self {
            next_sample: Instant::now(),
            sampled_group: false,
            recorded: ObservedHelpers {
                boot,
                truncated: false,
                ids: Vec::new(),
            },
        }
    }

    pub fn sample(&mut self, running: &mut Running, mut service_pending: impl FnMut(&mut Running)) {
        let now = Instant::now();
        if now < self.next_sample {
            return;
        }
        self.next_sample = now + SAMPLE_INTERVAL;

        // Check pending control between optional kernel queries. The caller
        // still owns the child and cannot reap the pinned leader in this loop.
        service_pending(running);
        let Some(pgid) = running.observation_group() else {
            return;
        };
        service_pending(running);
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
            return;
        }
        self.record_members(
            pgid,
            &members[..(count as usize).min(members.len())],
            || service_pending(running),
        );
    }

    fn record_members(
        &mut self,
        pgid: libc::pid_t,
        members: &[libc::pid_t],
        mut service_pending: impl FnMut(),
    ) {
        self.sampled_group = true;
        // A full buffer is indistinguishable from an incomplete enumeration.
        self.recorded.truncated |= members.len() == MAX_HELPERS;
        for &pid in members.iter().filter(|&&pid| pid != pgid) {
            service_pending();
            let Ok(member) = bsd_info(pid) else {
                continue;
            };
            // The PGID is pinned. Birth times identify members when rechecked
            // later, but wall-clock adjustments can change their ordering.
            if member.group != pgid as u32 || self.recorded.ids.contains(&member.identity) {
                continue;
            }
            if self.recorded.ids.len() == MAX_HELPERS {
                self.recorded.truncated = true;
                break;
            }
            self.recorded.ids.push(member.identity);
        }
    }

    pub fn finish(self) -> Option<ObservedHelpers> {
        self.sampled_group.then_some(self.recorded)
    }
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
        let boot = BootEvidence::new(&[7; 32], b"fixture host", b"fixture boot");
        assert!(Sampler::new(boot.clone()).finish().is_none());

        let mut sampled = Sampler::new(boot);
        let pgid = 23;
        sampled.record_members(pgid, &[pgid], || {});
        let observed = sampled.finish().expect("singleton group was observed");
        assert!(observed.ids.is_empty());
        assert!(!observed.truncated);
    }
}
