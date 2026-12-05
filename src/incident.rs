use std::{
    ffi::{CStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    pressure_monitor::incident::history, pressure_report::read_bounded_report,
    storage::validate_private_dir,
};

mod survivors;

fn open_child(directory: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: The parent fd and NUL-terminated name remain valid for the
    // duration of openat. The read-only flags do not require a mode argument.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful openat gives this caller ownership of a new fd.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_private_root(root: &Path) -> io::Result<File> {
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(root)?;
    validate_private_dir(&root.metadata()?)?;
    Ok(root)
}

fn open_regular_child(directory: &File, name: &CStr) -> io::Result<File> {
    let mut metadata = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: The directory fd and name are valid, and fstatat initializes
    // the stat structure on success without following a leaf symlink.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatat succeeded and initialized metadata.
    if unsafe { metadata.assume_init() }.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(crate::invalid("incident evidence must be a regular file"));
    }
    let file = open_child(directory, name, libc::O_NONBLOCK | libc::O_NOCTTY)?;
    if !file.metadata()?.is_file() {
        return Err(crate::invalid("incident evidence must be a regular file"));
    }
    Ok(file)
}

fn incident_history(root: &Path) -> io::Result<Vec<u8>> {
    let root = open_private_root(root)?;
    // Keep directory validation and the monitor file read anchored to the
    // same directory entries, even across a concurrent report replacement.
    let directory = open_child(&root, c"pressure", libc::O_DIRECTORY)?;
    validate_private_dir(&directory.metadata()?)?;
    Ok(read_bounded_report(open_regular_child(
        &directory,
        c"monitor.json",
    )?))
}

fn nominated_report(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(crate::invalid("workload report must be a regular file"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    Ok(read_bounded_report(file))
}

pub fn incident(root: &Path, args: &[OsString]) -> io::Result<i32> {
    let supplement = match args {
        [] => None,
        [flag, path] if flag == "--attempt-report" => Some((
            "nominated_attempt",
            nominated(nominated_report(Path::new(path)).ok().as_deref()),
        )),
        [flag, job] if flag == "--job" => {
            let id = job.to_str().unwrap_or_default();
            crate::protocol::check_id(id)?;
            Some(("job_survivors", survivors::report(root, id)))
        }
        _ => {
            return Err(crate::invalid(
                "usage: chill incident [--attempt-report FILE | --job ID]",
            ));
        }
    };
    let report = match incident_history(root) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(Vec::new()),
    };
    let mut view = history(report.as_deref());
    if let Some((name, value)) = supplement {
        view[name] = value;
    }
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &view)?;
    writeln!(stdout)?;
    Ok(0)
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

fn nominated(bytes: Option<&[u8]>) -> Value {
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
