use std::{fs, io};

pub(super) fn leader_only(pgid: libc::pid_t) -> bool {
    scan_group(pgid).unwrap_or(false)
}

fn scan_group(pgid: libc::pid_t) -> io::Result<bool> {
    // getpgid interprets numbers in our PID namespace. Reject a procfs mounted
    // in a different namespace or configured to hide process entries.
    let status = fs::read_to_string("/proc/self/status")?;
    let pid = std::process::id().to_string();
    if !status.lines().any(|line| {
        line.strip_prefix("NSpid:")
            .is_some_and(|ids| ids.trim() == pid)
    }) {
        return Ok(false);
    }
    let mounts = fs::read_to_string("/proc/self/mountinfo")?;
    let mut proc_mounts = mounts.lines().filter_map(|line| {
        let (mount, filesystem) = line.split_once(" - ")?;
        (mount.split_ascii_whitespace().nth(4)? == "/proc").then_some(filesystem)
    });
    let Some(proc_mount) = proc_mounts.next() else {
        return Ok(false);
    };
    if proc_mounts.next().is_some()
        || !proc_mount.starts_with("proc ")
        || proc_mount
            .split_ascii_whitespace()
            .nth(2)
            .is_none_or(|options| {
                options.split(',').any(|option| {
                    option.starts_with("hidepid=") && !matches!(option, "hidepid=0" | "hidepid=off")
                })
            })
    {
        return Ok(false);
    }

    // Procfs iteration can miss a moving member. Keep the pin when we
    // find another member or cannot inspect the visible process entries.
    let mut saw_leader = false;
    for entry in fs::read_dir("/proc")? {
        let Ok(pid) = entry?.file_name().to_string_lossy().parse::<libc::pid_t>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        // SAFETY: getpgid only observes membership in the matched PID namespace.
        match unsafe { libc::getpgid(pid) } {
            group if group == pgid && pid != pgid => return Ok(false),
            group if group == pgid => saw_leader = true,
            -1 if io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) => {
                return Ok(false);
            }
            _ => {}
        }
    }
    Ok(saw_leader)
}
