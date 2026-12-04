use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    os::unix::{ffi::OsStringExt, net::UnixStream},
    path::Path,
    thread,
    time::Duration,
};

use crate::{
    execution::now_ms,
    protocol::{
        Admission, AdmissionPreview, AdmissionWaitReason, Capture, HistoryMeasurement, Invocation,
        ObservedMemory, Outcome, Owner, Paging, PreviewVerdict, RecentStatus, Recovery, Release,
        ReleaseOrigin, Reply, Request, SecondSlotCheck, Status, TermAttempt, WorkloadHistory,
        check_id, read_frame, send_frame,
    },
    server::{SOCKET, TIMEOUT},
    storage::{private_dir, random},
};

pub fn service(root: &Path, args: &[OsString]) -> io::Result<i32> {
    let preference = match args {
        [action] if action == "pause" => Some(Admission::Paused),
        [action] if action == "resume" => Some(Admission::Open),
        [action] if action == "status" => None,
        _ => return Err(crate::invalid(crate::USAGE)),
    };
    let (reply, _) = ask(root, &Request::Admission(preference)).map_err(|error| {
        io::Error::other(format!("service admission could not be confirmed: {error}"))
    })?;
    let Reply::Admission(admission) = reply else {
        return Err(reply_error(reply));
    };
    println!(
        "admission={}",
        admission.map_or("unconfirmed", Admission::label)
    );
    Ok(0)
}

pub fn submit(root: &Path, mut args: Vec<OsString>, run: bool) -> io::Result<i32> {
    let (start, owner) = match args.as_slice() {
        [sep, _, ..] if run && sep == "--" => (1, None),
        [flag, _, sep, _, ..] if (flag == "--key" || flag == "--key-file") && sep == "--" => {
            (3, None)
        }
        [flag, _, opt, label, sep, _, ..]
            if (flag == "--key" || flag == "--key-file") && opt == "--owner" && sep == "--" =>
        {
            let label = label
                .to_str()
                .ok_or_else(|| crate::invalid("owner label must be UTF-8"))?;
            (5, Some(label.to_owned()))
        }
        _ => return Err(crate::invalid(crate::USAGE)),
    };
    let argv = args
        .split_off(start)
        .into_iter()
        .map(OsString::into_vec)
        .collect();
    let invocation = Invocation {
        cwd: env::current_dir()?.into_os_string().into_vec(),
        argv,
        env: env::vars_os()
            .map(|(key, value)| (key.into_vec(), value.into_vec()))
            .collect(),
    };
    let keyless = start == 1;
    let id = if keyless {
        format!("{:032x}", u128::from_be_bytes(random()?))
    } else if args[0] == "--key-file" {
        let path = Path::new(&args[1]);
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let id = match read_key(path) {
            Ok(id) => id,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let id: String = random::<16>()?
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                let mut draft = tempfile::NamedTempFile::new_in(parent)?;
                writeln!(draft, "{id}")?;
                draft.as_file().sync_all()?;
                match draft.persist_noclobber(path) {
                    Ok(_) => id,
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        read_key(path)?
                    }
                    Err(error) => return Err(error.error),
                }
            }
            Err(error) => return Err(error),
        };
        File::open(parent)?.sync_all()?;
        id
    } else {
        parse_id(&args[1])?
    };
    let request = if keyless {
        Request::Run {
            id: id.clone(),
            invocation,
        }
    } else {
        Request::Submit {
            id: id.clone(),
            invocation,
            owner,
        }
    };
    let (reply, _) = ask(root, &request).map_err(|error| {
        let advice = if keyless {
            "check status for this ID"
        } else {
            "retain and retry this ID"
        };
        io::Error::other(format!("submission for {id}: {error}; {advice}"))
    })?;
    match reply {
        Reply::Error(error) => return Err(io::Error::other(format!("job {id}: {error}"))),
        Reply::Job {
            status: status @ (Status::AcceptanceUnknown | Status::CancellationPending),
            ..
        } => {
            return Err(io::Error::other(format!("job {id}: {}", describe(&status))));
        }
        Reply::Job { .. } => {}
        reply => return Err(reply_error(reply)),
    }
    if run {
        wait(root, &id)
    } else {
        println!("{id}");
        Ok(0)
    }
}

pub fn observe(root: &Path, args: &[OsString], waiting: bool) -> io::Result<i32> {
    if !waiting && matches!(args, [flag] if flag == "--recent") {
        return recent(root);
    }
    if !waiting && args.is_empty() {
        let (reply, _) = ask(root, &Request::Active)?;
        let Reply::Active(jobs) = reply else {
            return Err(reply_error(reply));
        };
        for (id, status, owner) in jobs {
            println!(
                "{id} {} owner={}",
                describe(&status),
                Owner::label(owner.as_ref(), &id, &status)
            );
        }
        return Ok(0);
    }
    let id = lookup_id(args)?;
    if waiting {
        wait(root, &id)
    } else {
        let request = Request::Observe {
            id: id.clone(),
            output: false,
        };
        let (reply, _) = ask(root, &request)?;
        let Reply::Job {
            status,
            saving_result,
            owner,
            audit,
            recovery,
            admission_wait,
            overlap_wait,
            critical_pressure_checked_at_ms,
            ..
        } = reply
        else {
            return Err(reply_error(reply));
        };
        let audit = audit.as_deref();
        let description = if saving_result {
            "saving-result".to_owned()
        } else {
            describe(&status)
        };
        print!("{id} {description}");
        if matches!(recovery, Some(Recovery::Offer(_))) {
            print!(" (slot blocked)");
        }
        if let Some(audit) = audit {
            let reason = if audit.slot_occupied {
                "slot-occupied"
            } else {
                "slot-available"
            };
            print!(" reason={reason} submitted_ms={}", audit.submitted_ms);
            for (label, timestamp) in [
                ("granted_ms", audit.granted_ms),
                ("started_ms", audit.started_ms),
                ("finished_ms", audit.finished_ms),
            ] {
                if let Some(timestamp) = timestamp {
                    print!(" {label}={timestamp}");
                }
            }
            if let Some(preview) = audit.admission_preview {
                print_admission_preview(preview);
            } else if audit.second_slot_advice.is_none() {
                print!(" preview=unrecorded");
            }
            if let Some(advice) = audit.second_slot_advice {
                let result = match advice.check {
                    SecondSlotCheck::Eligible => "eligible",
                    SecondSlotCheck::Deferred { reason } => reason.label(),
                    SecondSlotCheck::DiskBelowFloor => "disk_below_floor",
                    SecondSlotCheck::DiskUnavailable => "disk_unavailable",
                };
                print!(
                    " second_slot_advice={result} advice_checked_at_ms={}",
                    advice.checked_at_ms
                );
                if let Some(pressure) = advice.pressure {
                    print!(" advice_pressure={}", pressure.label());
                }
                if let Some(inputs) = advice.inputs {
                    if let Some(paging) = inputs.paging {
                        print!(
                            " advice_paging_window_us={} advice_paging_page_bytes={} advice_swap_in_pages={} advice_swap_out_pages={} advice_max_swap_in_bytes_per_sec={} advice_max_swap_out_bytes_per_sec={}",
                            paging.interval_us,
                            paging.page_bytes,
                            paging.swap_in_pages,
                            paging.swap_out_pages,
                            paging.max_swap_in_bytes_per_sec,
                            paging.max_swap_out_bytes_per_sec,
                        );
                    } else {
                        print!(" advice_paging=not_compared");
                    }
                    if let Some(cpu) = inputs.cpu {
                        print!(
                            " advice_cpu_idle_ticks={} advice_cpu_total_ticks={} advice_min_cpu_idle_basis_points={}",
                            cpu.idle_ticks, cpu.total_ticks, cpu.min_idle_basis_points,
                        );
                    } else {
                        print!(" advice_cpu=not_compared");
                    }
                } else {
                    print!(" advice_inputs=not_recorded");
                }
            }
        }
        if let Some(wait) = admission_wait {
            let (label, free) = match wait.reason {
                AdmissionWaitReason::BelowFloor { free_bytes } => ("below_floor", Some(free_bytes)),
                AdmissionWaitReason::Unknown => ("unknown", None),
            };
            print!(
                " admission_wait={label} path={:?} floor_bytes={} checked_at_ms={}",
                wait.path, wait.floor_bytes, wait.checked_at_ms
            );
            if let Some(free) = free {
                print!(" free_bytes={free}");
            }
        }
        if let Some(wait) = overlap_wait {
            print!(
                " overlap_wait={} overlap_checked_at_ms={} overlap_retry={}",
                wait.reason.label(),
                wait.checked_at_ms,
                wait.reason.retry()
            );
        }
        if let Some(at) = critical_pressure_checked_at_ms {
            print!(" first_grant_wait=critical_pressure pressure_checked_at_ms={at}");
        }
        if let Some(Recovery::Released(release)) = &recovery {
            print!(" {}", describe_release(release));
        }
        print!(" owner={}", Owner::label(owner.as_ref(), &id, &status));
        println!();
        if matches!(status, Status::Exited { .. }) {
            match audit.and_then(|audit| audit.observed_memory) {
                Some(ObservedMemory::DarwinWait4LeaderMaxRss { bytes }) => println!(
                    "observed memory: Darwin wait4 peak RSS {bytes} B (leader and waited descendants)"
                ),
                None => println!("observed memory: unavailable"),
            }
        }
        if let Some(Recovery::Offer(offer)) = recovery {
            if audit.is_some_and(|audit| audit.started_ms.is_some()) {
                println!(
                    "The coordinator observed this build start. Its completion is unknown and its slot is held."
                );
            } else {
                println!(
                    "The coordinator granted this build a slot. Whether it launched or stopped is unknown."
                );
            }
            println!("Developer confirmation: I verified this build stopped. Release its slot.");
            println!(
                "A mistaken confirmation can overlap builds. Confirm only if the original build cannot start or continue."
            );
            println!("chill release {id} {offer}");
        }
        Ok(0)
    }
}

fn print_admission_preview(preview: AdmissionPreview) {
    let verdict = match preview.verdict {
        PreviewVerdict::NotApplicable => "not-applicable",
        PreviewVerdict::Defer => "defer",
        PreviewVerdict::InsufficientEvidence => "insufficient-evidence",
    };
    let pressure = preview.pressure.label();
    let paging = match preview.paging {
        Paging::Unavailable => "unavailable",
        Paging::NoBaseline => "no-baseline",
        Paging::Stale => "stale",
        Paging::Rollback => "rollback",
        Paging::Observed { .. } => "observed",
    };
    let workload = match preview.workload_memory {
        crate::protocol::WorkloadMemory::Unknown => "unknown",
    };
    print!(" preview={verdict} pressure={pressure} paging={paging} workload_memory={workload}");
    if let Some(sample_mono_us) = preview.sample_mono_us {
        print!(" sample_mono_us={sample_mono_us}");
    }
    if let Paging::Observed {
        window_start_mono_us,
        window_us,
        swap_in_pages,
        swap_out_pages,
    } = preview.paging
    {
        print!(
            " paging_start_mono_us={window_start_mono_us} paging_window_us={window_us} swap_in_pages={swap_in_pages} swap_out_pages={swap_out_pages}"
        );
    }
}

fn recent(root: &Path) -> io::Result<i32> {
    let (reply, _) = ask(root, &Request::Recent)?;
    let Reply::Recent(jobs) = reply else {
        return Err(reply_error(reply));
    };
    let now = now_ms();
    for job in jobs {
        let description = match job.status {
            RecentStatus::Job(_) if job.saving_result => "saving-result".into(),
            RecentStatus::Job(status) => describe(&status),
            RecentStatus::Exited {
                outcome,
                cancel_requested,
            } => format!(
                "{}{}",
                describe_outcome(outcome),
                describe_term(cancel_requested)
            ),
        };
        print!("{} {description}", job.id);
        if job.slot_released {
            print!(" (slot released)");
        } else if matches!(
            job.status,
            RecentStatus::Job(Status::LaunchUnknown | Status::CannotVerify)
        ) {
            print!(" (slot held)");
        }
        if let Some(audit) = job.audit {
            let reason = if audit.slot_occupied {
                "slot-occupied"
            } else {
                "slot-available"
            };
            let (label, end) = if matches!(job.status, RecentStatus::Job(Status::Queued)) {
                ("waiting_ms", Some(now))
            } else {
                ("wait_ms", audit.granted_ms.or(audit.finished_ms))
            };
            let elapsed = end.and_then(|end| end.checked_sub(audit.submitted_ms));
            let elapsed = elapsed.map_or_else(|| "unknown".into(), |ms| ms.to_string());
            print!(" reason={reason} {label}={elapsed}");
            for (label, timestamp) in [
                ("started_ms", audit.started_ms),
                ("finished_ms", audit.finished_ms),
            ] {
                if let Some(timestamp) = timestamp {
                    print!(" {label}={timestamp}");
                }
            }
        } else {
            print!(" reason=unknown wait_ms=unknown");
        }
        println!();
        if let Some(history) = job.workload_history {
            print_workload_history(history);
        }
    }
    Ok(0)
}

fn print_workload_history(history: WorkloadHistory) {
    let WorkloadHistory {
        exited_zero,
        failed,
        aborted,
        term_accepted,
        rss_samples,
        wall_samples,
        peak_wait4_rss_bytes,
        max_recorded_wall_ms,
        latest_recorded_wall_ms,
    } = history;
    let total = u16::from(exited_zero) + u16::from(failed) + u16::from(aborted);
    if total == 0 {
        println!(
            "  workload history unknown (no matching retained receipts); admission_effect=none"
        );
        return;
    }

    let measurement = |sample: Option<HistoryMeasurement>, unit: &str| {
        sample.map_or_else(
            || "unknown".into(),
            |HistoryMeasurement { value, lower_bound }| {
                let bound = if lower_bound { " (lower bound)" } else { "" };
                format!("{value} {unit}{bound}")
            },
        )
    };
    println!(
        "  workload history exact invocation: {total} receipts ({exited_zero} exited zero, {failed} failed, {aborted} signalled; TERM accepted on {term_accepted}); wait4 peak RSS {} ({rss_samples}/{total} samples; leader and waited descendants); recorded wall max {} latest {} ({wall_samples}/{total} samples); missing=tree-peak,io,disk-high-water,warm-cold,class-prior; admission_effect=none",
        measurement(peak_wait4_rss_bytes, "bytes"),
        measurement(max_recorded_wall_ms, "ms"),
        measurement(latest_recorded_wall_ms, "ms"),
    );
}

pub fn cancel(root: &Path, args: &[OsString]) -> io::Result<i32> {
    let id = lookup_id(args)?;
    let (reply, _) = ask(root, &Request::Cancel { id: id.clone() }).map_err(|error| {
        io::Error::other(format!(
            "cancellation for {id} could not be confirmed: {error}; check status or retry cancellation with this ID"
        ))
    })?;
    match reply {
        Reply::Job {
            status:
                status @ (Status::Cancelled
                | Status::Cancelling {
                    signalled: true, ..
                }
                | Status::Exited {
                    cancel_requested: Some(TermAttempt::Accepted),
                    ..
                }
                | Status::SignalUnavailable {
                    cancel_requested: Some(TermAttempt::Accepted),
                    ..
                }),
            ..
        } => {
            println!("{id} {}", describe(&status));
            Ok(0)
        }
        Reply::Job {
            status: Status::CannotVerify,
            ..
        } => Err(io::Error::other(format!(
            "cancellation for {id} could not be confirmed (cannot_verify); check status or retry cancellation with this ID"
        ))),
        Reply::Job { status, .. } => Err(io::Error::other(format!(
            "job {id}: cannot cancel ({})",
            describe(&status)
        ))),
        Reply::Error(error) => Err(io::Error::other(format!("job {id}: {error}"))),
        reply => Err(reply_error(reply)),
    }
}

pub fn release(root: &Path, args: &[OsString]) -> io::Result<i32> {
    let [id, offer] = args else {
        return Err(crate::invalid(crate::USAGE));
    };
    let id = parse_id(id)?;
    let request = Request::Release {
        id: id.clone(),
        offer: parse_id(offer)?,
    };
    let (reply, _) = ask(root, &request).map_err(|error| {
        io::Error::other(format!(
            "release for {id} could not be confirmed: {error}; retry the same confirmation"
        ))
    })?;
    match reply {
        Reply::Job {
            recovery: Some(Recovery::Released(release)),
            ..
        } => {
            println!("{id} launch-unknown {}", describe_release(&release));
            Ok(0)
        }
        Reply::StaleRelease => {
            eprintln!("{id} stale release offer; check status for the current hold");
            Ok(1)
        }
        reply => Err(io::Error::other(format!(
            "release for {id} failed: {}; retry the same confirmation",
            reply_error(reply)
        ))),
    }
}

fn describe_release(release: &Release) -> String {
    let origin = match release.origin {
        ReleaseOrigin::VerifiedReboot => "verified-reboot".to_owned(),
        ReleaseOrigin::Operator { peer_uid, .. } => format!("operator peer_uid={peer_uid}"),
    };
    format!(
        "slot-released origin={origin} released_ms={}",
        release.released_ms
    )
}

fn wait(root: &Path, id: &str) -> io::Result<i32> {
    let request = Request::Observe {
        id: id.to_owned(),
        output: true,
    };
    loop {
        let (reply, mut stream) = ask(root, &request).map_err(|error| {
            io::Error::other(format!("wait for {id}: {error}; rejoin with this ID"))
        })?;
        let Reply::Job {
            status,
            lengths,
            recovery,
            ..
        } = reply
        else {
            return Err(reply_error(reply));
        };
        match status {
            Status::Queued
            | Status::OwnerPending
            | Status::Running { .. }
            | Status::Cancelling { .. }
            | Status::SignalUnavailable { .. } => {
                thread::sleep(Duration::from_millis(100));
            }
            Status::Exited {
                outcome,
                capture,
                retained: true,
                ..
            } => {
                let [out, err] =
                    lengths.ok_or_else(|| io::Error::other("missing output lengths"))?;
                if io::copy(&mut (&mut stream).take(out), &mut io::stdout().lock())? != out
                    || io::copy(&mut (&mut stream).take(err), &mut io::stderr().lock())? != err
                {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "incomplete build output; rejoin to retry",
                    ));
                }
                io::stdout().flush()?;
                match capture {
                    Capture::Complete => {}
                    Capture::Truncated => eprintln!(
                        "chill: output exceeded 4 MiB per stream; showing retained prefixes"
                    ),
                    Capture::Incomplete => {
                        eprintln!("chill: output capture failed; showing available bytes")
                    }
                }
                return Ok(outcome.code());
            }
            status => {
                let detail = match recovery {
                    Some(Recovery::Offer(_)) => " (slot blocked; check status)".to_owned(),
                    Some(Recovery::Released(release)) => format!(" {}", describe_release(&release)),
                    None => String::new(),
                };
                return Err(io::Error::other(format!(
                    "job {id}: {}{detail}",
                    describe(&status)
                )));
            }
        }
    }
}

fn describe(status: &Status) -> String {
    match status {
        Status::Queued => "queued".into(),
        Status::Cancelled => "cancelled".into(),
        Status::OwnerDeparted => "owner_departed (caller exited before launch grant)".into(),
        Status::OwnerUnverified(errno) => format!(
            "owner_unverified (withdrawn before launch: {})",
            io::Error::from_raw_os_error(*errno)
        ),
        Status::CancellationPending => {
            "cancellation-pending (this job will not launch; retry cancellation)".into()
        }
        Status::AcceptanceUnknown => {
            "acceptance-unknown (submission could not be confirmed; this job will not launch)"
                .into()
        }
        Status::Running { pid } => format!("running pid={pid}"),
        Status::Cancelling { pid, signalled } => format!(
            "cancelling pid={pid} cancel_requested=term {}",
            if *signalled {
                "signalled"
            } else {
                "no-signalable-member"
            }
        ),
        Status::SignalUnavailable {
            pid,
            cancel_requested,
        } => format!(
            "signal_unavailable pid={pid}{} (slot held)",
            describe_term(*cancel_requested)
        ),
        Status::LaunchUnknown => "launch-unknown".into(),
        Status::OwnerPending => "owner-pending".into(),
        Status::CannotVerify => "cannot_verify".into(),
        Status::Exited {
            outcome,
            retained,
            capture,
            cancel_requested,
        } => {
            let result = describe_outcome(*outcome);
            let mut result = match (retained, capture) {
                (false, _) => format!("{result} output-expired"),
                (true, Capture::Truncated) => format!("{result} output-truncated"),
                (true, Capture::Incomplete) => format!("{result} output-incomplete"),
                (true, Capture::Complete) => result,
            };
            result.push_str(describe_term(*cancel_requested));
            result
        }
        Status::SpawnFailed(errno) => {
            format!("spawn-failed ({})", io::Error::from_raw_os_error(*errno))
        }
        Status::Abandoned => "abandoned (daemon stopped before launch)".into(),
    }
}

fn describe_outcome(outcome: Outcome) -> String {
    match outcome {
        Outcome::Exit(code) => format!("exited code={code}"),
        Outcome::Signal(signal) => format!("signaled signal={signal}"),
    }
}

fn describe_term(attempt: Option<TermAttempt>) -> &'static str {
    match attempt {
        None => "",
        Some(TermAttempt::Unknown) => " cancel_requested=term acceptance-unknown",
        Some(TermAttempt::Accepted) => " cancel_requested=term signalled",
        Some(TermAttempt::NoSignalableMember) => " cancel_requested=term no-signalable-member",
        Some(TermAttempt::Unavailable) => " cancel_requested=term unavailable",
    }
}

fn ask(root: &Path, request: &Request) -> io::Result<(Reply, BufReader<UnixStream>)> {
    private_dir(root)?;
    let socket = root.join(SOCKET);
    let mut stream = UnixStream::connect(&socket).map_err(|error| {
        if matches!(request, Request::Admission(None))
            && matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
        {
            return io::Error::new(
                error.kind(),
                format!("no Chill service listener accepted the connection at {socket:?}: {error}"),
            );
        }
        error
    })?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    send_frame(&mut stream, request)?;
    let mut reader = BufReader::new(stream);
    let mut reply = read_frame(&mut reader)?;
    if let Reply::ConfirmCaller(nonce) = &reply
        && matches!(request, Request::Run { .. })
    {
        send_frame(reader.get_mut(), nonce)?;
        reply = read_frame(&mut reader)?;
    }
    Ok((reply, reader))
}

fn reply_error(reply: Reply) -> io::Error {
    match reply {
        Reply::Error(error) => io::Error::other(error),
        _ => io::Error::other("unexpected coordinator response"),
    }
}

fn lookup_id(args: &[OsString]) -> io::Result<String> {
    match args {
        [id] => parse_id(id),
        [flag, path] if flag == "--key-file" => read_key(Path::new(path)),
        _ => Err(crate::invalid(crate::USAGE)),
    }
}

fn parse_id(id: &OsString) -> io::Result<String> {
    let id = id
        .to_str()
        .ok_or_else(|| crate::invalid("job ID must be ASCII"))?;
    check_id(id)?;
    Ok(id.to_owned())
}

fn read_key(path: &Path) -> io::Result<String> {
    let mut contents = String::new();
    fs::File::open(path)?
        .take(34)
        .read_to_string(&mut contents)?;
    let id = contents.strip_suffix('\n').unwrap_or(&contents);
    check_id(id)?;
    Ok(id.to_owned())
}
