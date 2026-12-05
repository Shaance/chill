use std::{
    fs,
    io::{self, BufReader, Write},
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
    overlap::Classifier,
    pressure_monitor::{INTERVAL_MS, QueueCounts},
    pressure_report,
    protocol::{Reply, Request, Status, peer::peer_credentials, read_frame, send_frame},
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
    let classifier = scheduler.classifier().map(Arc::new);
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
    let pressure_sender = Arc::downgrade(&sender);
    start_ingress(
        || thread::Builder::new().spawn(move || listen(listener, sender, classifier)),
        || {
            if !pressure_enabled {
                return Ok(());
            }
            let interval = Duration::from_millis(INTERVAL_MS);
            let readings = iter::once_with(move || host_memory::read(host_memory::CAPTURE_LIMIT))
                .chain(iter::from_fn(move || {
                    thread::sleep(interval);
                    Some(host_memory::read(host_memory::CAPTURE_LIMIT))
                }));
            start_pressure(&root, pressure_sender, readings).map(drop)
        },
        io::stderr().lock(),
    )?;
    let error = scheduler.run(receiver).unwrap_err();
    eprintln!("chill: scheduler stopped: {error}");
    // Keep the singleton lock until the OS closes the listener and terminates its workers.
    std::process::exit(125);
}

fn start_ingress(
    start_listener: impl FnOnce() -> io::Result<JoinHandle<()>>,
    start_monitor: impl FnOnce() -> io::Result<()>,
    mut diagnostics: impl Write,
) -> io::Result<JoinHandle<()>> {
    let listener = start_listener()?;
    if start_monitor().is_err() {
        let _ = writeln!(
            diagnostics,
            "chill: pressure monitor initialization failed (thread)"
        );
    }
    Ok(listener)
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
                .send((Request::Active, None, None, None, reply))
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

fn listen(listener: UnixListener, sender: Arc<Sender<Mail>>, classifier: Option<Arc<Classifier>>) {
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
            let classifier = classifier.clone();
            if let Ok(worker) = thread::Builder::new().spawn(move || {
                let _ = exchange(stream, sender, classifier.as_deref());
            }) {
                workers.push(worker);
            }
        }
    }
}

fn exchange(
    stream: UnixStream,
    scheduler: Sender<Mail>,
    classifier: Option<&Classifier>,
) -> io::Result<()> {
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
    let mut request = read_frame(&mut reader)?;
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
    let classified = match (classifier, &mut request) {
        (
            Some(classifier),
            Request::Submit { invocation, .. } | Request::Run { invocation, .. },
        ) => invocation
            .validate()
            .ok()
            .and_then(|()| classifier.classify(invocation)),
        _ => None,
    };
    let (reply, receiver) = mpsc::channel();
    scheduler
        .send((request, uid, caller, classified, reply))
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
    use std::{cell::Cell, os::unix::fs::PermissionsExt};

    use super::*;
    use crate::{
        execution::attempt_owner::{AttemptResult, Control, ControlReply, Identity},
        host_memory::{ClockStamp, Level, SwapCounters},
        protocol::{Invocation, Phase},
        storage::{self, Record},
    };

    fn warning_sample(index: u64) -> Sample {
        let mono_us = index * INTERVAL_MS * 1_000;
        Sample {
            clock: Ok(ClockStamp::from_micros(mono_us, mono_us)),
            sampled_unix_ms: index * INTERVAL_MS,
            level: Some(Level::Warning),
            swap: Some(SwapCounters {
                in_pages: 0,
                out_pages: index * 1024,
                page_bytes: 16_384,
            }),
        }
    }

    #[test]
    fn pressure_thread_start_failure_reports_once_and_queue_responds() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut scheduler = Scheduler::replay(Storage::lock(root.path()).unwrap(), None).unwrap();
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || scheduler.run(receiver));
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut diagnostics = Vec::new();
        // Exhaust only the budget for these two initial launches. Ordinary
        // connections can still get workers after the optional start fails.
        let available = Cell::new(Some(()));
        let take_slot = || {
            available
                .take()
                .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "unavailable worker"))
        };
        let ingress = start_ingress(
            || {
                take_slot()?;
                thread::Builder::new().spawn(move || exchange(server, sender, None).unwrap())
            },
            take_slot,
            &mut diagnostics,
        )
        .expect("the optional observer took the required listener thread");
        assert_eq!(
            diagnostics,
            b"chill: pressure monitor initialization failed (thread)\n"
        );
        send_frame(&mut client, &Request::Active).unwrap();
        let reply: Reply = read_frame(&mut BufReader::new(client)).unwrap();
        assert!(matches!(reply, Reply::Active(jobs) if jobs.is_empty()));
        ingress.join().unwrap();
        assert!(worker.join().unwrap().is_err());
        assert!(!root.path().join(pressure_report::REPORT_PATH).exists());
    }

    #[test]
    fn pressure_reports_one_dry_decision_with_an_empty_scheduler() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let mut scheduler = Scheduler::replay(storage, None).unwrap();
        let (sender, receiver) = mpsc::channel();
        let sender = Arc::new(sender);
        let worker = thread::spawn(move || scheduler.run(receiver));
        let readings = (0..7).map(warning_sample);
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
    fn pressure_defers_decision_until_the_scheduler_queue_is_empty() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let storage = Storage::lock(root.path()).unwrap();
        let held = "a".repeat(32);
        let queued = "b".repeat(32);
        let identity = Identity {
            id: held.clone(),
            nonce: [7; 16],
        };
        let attempt = root.path().join(&identity.id);
        fs::create_dir(&attempt).unwrap();
        let owner = UnixListener::bind(identity.socket(root.path())).unwrap();
        let owner_identity = Identity {
            id: held.clone(),
            nonce: identity.nonce,
        };
        owner.set_nonblocking(true).unwrap();
        let (stop, stopping) = mpsc::channel();
        let owner_worker = thread::spawn(move || {
            // A nonce-matched owner finishing an already-admitted grant
            // allows new work to queue without launching a subprocess here.
            while matches!(stopping.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                let (mut stream, _) = match owner.accept() {
                    Ok(peer) => peer,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("fixture owner accept failed: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let (request, control): (Identity, Control) =
                    read_frame(&mut BufReader::new(&mut stream)).unwrap();
                assert_eq!(request, owner_identity);
                assert!(matches!(control, Control::Status));
                send_frame(&mut stream, &(&owner_identity, ControlReply::Finishing)).unwrap();
            }
        });
        storage
            .write(
                &held,
                &Record {
                    fingerprint: "held-fixture".into(),
                    owner: None,
                    phase: Phase::Granted,
                    audit: None,
                    boot: None,
                    release: None,
                    release_boot: None,
                    nonce: Some(identity.nonce),
                    paired_grant: None,
                },
            )
            .unwrap();
        let mut scheduler = Scheduler::replay(storage, None).unwrap();
        let (sender, receiver) = mpsc::channel();
        let sender = Arc::new(sender);
        let worker = thread::spawn(move || scheduler.run(receiver));
        let request = |request| {
            let (reply, response) = mpsc::channel();
            // SAFETY: geteuid takes no arguments.
            let uid = unsafe { libc::geteuid() };
            sender
                .send((request, Some(uid), None, None, reply))
                .unwrap();
            response.recv_timeout(Duration::from_secs(2)).unwrap().reply
        };
        // Submit after replay. A replayed queued record would be abandoned.
        let submitted = request(Request::Submit {
            id: queued.clone(),
            owner: None,
            invocation: Invocation {
                cwd: b"/".to_vec(),
                argv: vec![b"/usr/bin/true".to_vec()],
                env: vec![],
            },
        });
        assert!(matches!(
            submitted,
            Reply::Job {
                status: Status::Queued,
                ..
            }
        ));
        assert!(
            matches!(request(Request::Active), Reply::Active(jobs) if matches!(
                jobs.as_slice(), [(a, Status::OwnerPending, _), (b, Status::Queued, _)] if a == &held && b == &queued
            ))
        );

        let (sampled, saw_busy) = mpsc::channel();
        let (drained, resume_sampling) = mpsc::channel();
        let readings = (0..7).map(move |index| {
            if index == 5 {
                sampled.send(()).unwrap();
                resume_sampling
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap();
            }
            warning_sample(index)
        });
        let monitor = start_pressure(root.path(), Arc::downgrade(&sender), readings).unwrap();
        saw_busy.recv_timeout(Duration::from_secs(2)).unwrap();
        let report_path = root.path().join(pressure_report::REPORT_PATH);
        let read_report = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap()
        };
        let report = read_report();
        assert!(report["open_episode"].is_number());
        assert!(
            !report["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["event"]["kind"] == "dry_decision"),
            "the pressure observer treated held and queued work as empty"
        );

        assert!(matches!(
            request(Request::Cancel { id: queued }),
            Reply::Job {
                status: Status::Cancelled,
                ..
            }
        ));
        let receipt = serde_json::to_vec(&(&identity, AttemptResult::NotLaunched)).unwrap();
        storage::replace(
            &fs::File::open(&attempt).unwrap(),
            &attempt.join("receipt"),
            &receipt,
        )
        .unwrap();
        assert!(matches!(
            request(Request::Observe {
                id: held,
                output: false
            }),
            Reply::Job {
                status: Status::Abandoned,
                ..
            }
        ));
        assert!(matches!(request(Request::Active), Reply::Active(jobs) if jobs.is_empty()));
        stop.send(()).unwrap();
        owner_worker.join().unwrap();
        drained.send(()).unwrap();
        monitor.join().unwrap().unwrap();
        drop(sender);
        assert!(worker.join().unwrap().is_err());

        let report = read_report();
        let decisions: Vec<_> = report["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| &event["event"])
            .filter(|event| event["kind"] == "dry_decision")
            .collect();
        assert_eq!(decisions.len(), 1);
        assert_eq!(
            decisions[0]["queue"],
            serde_json::json!({"held": 0, "queued": 0})
        );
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
