use std::{
    fs,
    io::{self, BufReader},
    iter,
    os::unix::{
        fs::FileTypeExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        Arc, Weak,
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    caller::Caller,
    execution::require_waitable_children,
    host_memory::{self, Sample},
    pressure_monitor::{INTERVAL_MS, QueueCounts},
    pressure_report,
    protocol::{Reply, Request, Status, peer_credentials, read_frame, send_frame},
    scheduler::{Mail, Scheduler},
    storage::Storage,
};

pub const SOCKET: &str = "control.sock";
pub const TIMEOUT: Duration = Duration::from_secs(10);

pub fn serve(root: &Path, pressure_enabled: bool) -> io::Result<()> {
    require_waitable_children()?;
    let root = root.canonicalize()?;
    let storage = Storage::lock(&root)?;
    let boot = storage.boot_evidence();
    let mut scheduler = Scheduler::replay(storage, boot)?;
    let socket = root.join(SOCKET);
    match fs::symlink_metadata(&socket) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => {
            return Err(crate::invalid(
                "control socket path exists and is not a socket",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(socket)?;
    let (sender, receiver) = mpsc::channel();
    let sender = Arc::new(sender);
    if pressure_enabled {
        let interval = Duration::from_millis(INTERVAL_MS);
        let readings =
            iter::once_with(move || host_memory::read(interval)).chain(iter::from_fn(move || {
                thread::sleep(interval);
                Some(host_memory::read(interval))
            }));
        start_pressure(&root, Arc::downgrade(&sender), readings)?;
    }
    thread::Builder::new().spawn(move || listen(listener, sender))?;
    let error = scheduler.run(receiver).unwrap_err();
    eprintln!("chill: scheduler stopped: {error}");
    // Keep the singleton lock until the OS closes the listener and terminates its workers.
    std::process::exit(125);
}

fn start_pressure(
    root: &Path,
    sender: Weak<Sender<Mail>>,
    readings: impl Iterator<Item = Sample> + Send + 'static,
) -> io::Result<JoinHandle<io::Result<()>>> {
    let root = root.to_owned();
    thread::Builder::new().spawn(move || {
        pressure_report::run(&root, readings, || {
            let (reply, receiver) = mpsc::channel();
            sender
                .upgrade()?
                .send((Request::Active, None, None, reply))
                .ok()?;
            let Reply::Active(jobs) = receiver.recv_timeout(Duration::from_secs(1)).ok()?.reply
            else {
                return None;
            };
            let queued = jobs
                .iter()
                .filter(|(_, status, _)| matches!(status, Status::Queued))
                .count();
            Some(QueueCounts {
                held: jobs.len() - queued,
                queued,
            })
        })
    })
}

fn listen(listener: UnixListener, sender: Arc<Sender<Mail>>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                eprintln!("chill: listener: {error}");
                break;
            }
        };
        workers.retain(|worker| !worker.is_finished());
        if workers.len() < 32 {
            let sender = sender.as_ref().clone();
            if let Ok(worker) = thread::Builder::new().spawn(move || {
                let _ = exchange(stream, sender);
            }) {
                workers.push(worker);
            }
        }
    }
}

fn exchange(stream: UnixStream, scheduler: Sender<Mail>) -> io::Result<()> {
    let (uid, pid) = peer_credentials(&stream)?;
    // SAFETY: geteuid takes no arguments.
    if uid.is_some() && uid != Some(unsafe { libc::geteuid() }) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socket peer has a different UID",
        ));
    }
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut reader = BufReader::new(stream);
    let request = read_frame(&mut reader)?;
    let caller = if matches!(request, Request::Run { .. }) {
        match Caller::attach(&mut reader, pid) {
            Ok(caller) => Some(caller),
            Err(error) => {
                return send_frame(
                    reader.get_mut(),
                    &Reply::Error(format!(
                        "caller identity unavailable: {error}; no request was accepted"
                    )),
                );
            }
        }
    } else {
        None
    };
    let (reply, receiver) = mpsc::channel();
    scheduler
        .send((request, uid, caller, reply))
        .map_err(io::Error::other)?;
    let response = receiver.recv().map_err(io::Error::other)?;
    let mut stream = reader.into_inner();
    send_frame(&mut stream, &response.reply)?;
    if let Some(output) = response.output {
        for mut file in output {
            io::copy(&mut file, &mut stream)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::host_memory::{ClockStamp, Level, SwapCounters};

    #[test]
    fn pressure_reports_one_dry_decision_with_an_empty_scheduler() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let mut scheduler = Scheduler::replay(storage, None).unwrap();
        let (sender, receiver) = mpsc::channel();
        let sender = Arc::new(sender);
        let worker = thread::spawn(move || scheduler.run(receiver));
        let readings = (0..7).map(|index| Sample {
            clock: Ok(ClockStamp::from_micros(
                index * INTERVAL_MS * 1_000,
                index * INTERVAL_MS * 1_000,
            )),
            sampled_unix_ms: index * INTERVAL_MS,
            level: Some(Level::Warning),
            swap: Some(SwapCounters {
                in_pages: 0,
                out_pages: index * 1024,
                page_bytes: 16_384,
            }),
        });
        let monitor = start_pressure(root.path(), Arc::downgrade(&sender), readings).unwrap();
        monitor.join().unwrap().unwrap();
        drop(sender);
        assert!(worker.join().unwrap().is_err());
        let storage = Storage::lock(root.path()).unwrap();
        assert!(
            storage
                .ids()
                .expect("monitor output contaminated the queue job namespace")
                .is_empty()
        );

        let path = root.path().join(pressure_report::REPORT_PATH);
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let report: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(report["basis"], "historical_observation");
        assert_eq!(report["verified_present_health"], false);
        let decisions: Vec<_> = report["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| &item["event"])
            .filter(|event| event["kind"] == "dry_decision")
            .collect();
        assert_eq!(decisions.len(), 1);
        let decision = decisions[0];
        assert_eq!(
            decision["queue"],
            serde_json::json!({"held": 0, "queued": 0})
        );
        assert_eq!(decision["next_comparable"]["state"], "observed");
        assert!(decision["action"].is_null());
        assert_eq!(decision["ran"], false);
    }

    #[test]
    fn pressure_does_not_keep_the_listener_mailbox_alive() {
        let root = tempfile::tempdir().unwrap();
        let (sender, mailbox) = mpsc::channel();
        let sender = Arc::new(sender);
        let (readings, stream) = mpsc::sync_channel::<Sample>(0);
        let monitor =
            start_pressure(root.path(), Arc::downgrade(&sender), stream.into_iter()).unwrap();

        // Removing the last ordinary sender must disconnect the mailbox even
        // while the monitor is blocked waiting for a reading.
        drop(sender);
        let result = mailbox.recv_timeout(Duration::from_secs(1));
        drop(readings);
        monitor.join().unwrap().unwrap();
        assert!(
            matches!(result, Err(mpsc::RecvTimeoutError::Disconnected)),
            "the pressure observer kept the listener mailbox open"
        );
    }
}
