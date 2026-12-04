use std::{
    ffi::{CStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    host_memory::Sample,
    pressure_monitor::{
        Monitor, QueueCounts,
        incident::{history, nominated},
    },
    storage::{STAGING_PREFIX, private_dir, random, replace, validate_private_dir},
};

mod survivors;

pub const REPORT_PATH: &str = "pressure/monitor.json";
const REPORT_LIMIT: u64 = 512 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(60);

fn reclaim_staging(report_directory: &Path, directory: &File) -> io::Result<()> {
    let mut removed = false;
    for entry in fs::read_dir(report_directory)? {
        let entry = entry?;
        let name = entry.file_name();
        // The pinned tempfile builder appends six ASCII alphanumeric bytes.
        let matching_name = name
            .to_str()
            .and_then(|name| name.strip_prefix(STAGING_PREFIX))
            .is_some_and(|tail| {
                tail.len() == 6 && tail.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
        if !matching_name || !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(opened) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        else {
            continue;
        };
        let actual = opened.metadata()?;
        let named = fs::symlink_metadata(&path)?;
        if actual.is_file()
            && named.is_file()
            && (actual.dev(), actual.ino()) == (named.dev(), named.ino())
        {
            fs::remove_file(path)?;
            removed = true;
        }
    }
    if removed {
        directory.sync_all()?;
    }
    Ok(())
}

fn previous_report(path: &Path) -> Option<Vec<u8>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Vec::new()),
    };
    Some(read_bounded_report(file))
}

fn read_bounded_report(file: File) -> Vec<u8> {
    let mut bytes = Vec::new();
    if file.metadata().is_ok_and(|metadata| metadata.is_file())
        && file.take(REPORT_LIMIT + 1).read_to_end(&mut bytes).is_ok()
        && bytes.len() as u64 <= REPORT_LIMIT
    {
        bytes
    } else {
        Vec::new()
    }
}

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

fn initialize(root: &Path) -> Result<(PathBuf, File, String), &'static str> {
    let path = root.join(REPORT_PATH);
    let report_directory = path
        .parent()
        .expect("pressure report has a parent directory");
    match DirBuilder::new().mode(0o700).create(report_directory) {
        Ok(()) => File::open(root)
            .map_err(|_| "open")?
            .sync_all()
            .map_err(|_| "directory")?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("directory"),
    }
    if !fs::symlink_metadata(report_directory)
        .map_err(|_| "directory")?
        .is_dir()
    {
        return Err("directory");
    }
    private_dir(report_directory).map_err(|_| "directory")?;
    let directory = File::open(report_directory).map_err(|_| "open")?;
    reclaim_staging(report_directory, &directory).map_err(|_| "directory")?;
    let epoch = format!(
        "{:032x}",
        u128::from_be_bytes(random().map_err(|_| "entropy")?)
    );
    Ok((path, directory, epoch))
}

pub fn run(
    root: &Path,
    readings: impl Iterator<Item = Sample>,
    queue: impl Fn() -> Option<QueueCounts>,
) -> io::Result<()> {
    let (path, directory, epoch) = match initialize(root) {
        Ok(report) => report,
        Err(category) => {
            eprintln!("chill: pressure monitor initialization failed ({category})");
            return Ok(());
        }
    };
    let previous = previous_report(&path);
    let mut readings = readings.peekable();
    let Some(first) = readings.peek() else {
        return Ok(());
    };
    let mut monitor = Monitor::new(epoch, first.sampled_unix_ms, previous.as_deref());
    let mut last_published: Option<Instant> = None;
    for reading in readings {
        monitor.observe(reading, &queue);
        if monitor.dirty() || last_published.is_none_or(|last| last.elapsed() >= HEARTBEAT) {
            let bytes = monitor.encode()?;
            // A failed write leaves the preceding observation historical.
            // Retry at the next scheduled sample, without an extra log or wake.
            if replace(&directory, &path, &bytes).is_ok() {
                monitor.mark_published();
                last_published = Some(Instant::now());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::symlink},
        sync::mpsc,
        thread,
    };

    use super::*;
    use crate::{
        execution::now_ms,
        host_memory::{ClockStamp, Level, SwapCounters},
    };

    #[test]
    fn pressure_delayed_consumer_retains_capture_time() {
        let root = tempfile::tempdir().unwrap();
        let consumed_ms = now_ms();
        let capture_ms = consumed_ms - 120_000;
        let samples = (0..6).map(|index| Sample {
            level: Some(Level::Warning),
            clock: Ok(ClockStamp::from_micros(
                index * 4_000_000,
                index * 4_000_000,
            )),
            sampled_unix_ms: capture_ms + index * 4_000,
            swap: Some(SwapCounters {
                page_bytes: 16_384,
                in_pages: 0,
                out_pages: index * 1024,
            }),
        });
        run(root.path(), samples, || {
            Some(QueueCounts { held: 0, queued: 0 })
        })
        .unwrap();
        let bytes = fs::read(root.path().join(REPORT_PATH)).unwrap();
        let report: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let last = report["last_sample"]["sampled_unix_ms"].as_u64().unwrap();
        assert_eq!(
            last,
            capture_ms + 20_000,
            "delayed evidence was stamped at report time"
        );
        assert!(consumed_ms.saturating_sub(last) > HEARTBEAT.as_millis() as u64);
        assert_eq!(report["verified_present_health"], false);
        assert_eq!(report["monitor_epoch_unix_ms"], capture_ms);
        let events = report["events"].as_array().unwrap();
        assert!(
            events
                .iter()
                .all(|item| item["epoch_unix_ms"] == capture_ms)
        );
        let decision = &events
            .iter()
            .find(|item| item["event"]["kind"] == "dry_decision")
            .unwrap()["event"];
        assert_eq!(
            decision["entry_confirmed"]["sampled_unix_ms"],
            capture_ms + 16_000
        );
        assert_eq!(
            decision["decision_sample"]["sampled_unix_ms"],
            capture_ms + 16_000
        );
        assert_eq!(
            decision["next_comparable"]["observation"]["sampled_unix_ms"],
            last
        );
    }

    #[test]
    fn pressure_retention_reads_only_regular_non_symlink_files() {
        let root = tempfile::tempdir().unwrap();
        let unrelated = root.path().join("unrelated");
        fs::write(&unrelated, b"unrelated contents").unwrap();
        let report = root.path().join("monitor.json");
        assert_eq!(previous_report(&report), None);
        symlink(&unrelated, &report).unwrap();
        assert_eq!(previous_report(&report), Some(Vec::new()));
        fs::remove_file(&report).unwrap();

        let fifo = CString::new(report.as_os_str().as_bytes()).unwrap();
        // SAFETY: fifo points to a valid NUL-terminated path in the fixture.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (send, receive) = mpsc::channel();
        let reader = thread::spawn(move || send.send(previous_report(&report)).unwrap());
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(1)).unwrap(),
            Some(Vec::new())
        );
        reader.join().unwrap();
    }
}
