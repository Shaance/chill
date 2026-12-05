use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File},
    io::{self, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::DirBuilderExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
use super::helper_observation::{darwin::Sampler, sidecar};
use super::{Running, SpawnError, StreamCapture, require_waitable_children};
use crate::{
    invalid,
    protocol::{
        Invocation, ObservedMemory, Outcome, Phase, Status, TermAttempt, check_id,
        peer::peer_credentials, read_frame, send_frame,
    },
    storage::{self, SpawnPermit},
};

pub const ENTRY: &str = "--internal-attempt-owner";
const READY: u8 = 1;
const GO: u8 = 2;
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);
const CONTROL_TIMEOUT: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub id: String,
    pub nonce: [u8; 16],
}

impl Identity {
    pub fn socket(&self, root: &Path) -> PathBuf {
        // No longer than control.sock, including on Darwin's short sun_path.
        // The name is only a locator. Commands must match the whole identity.
        let nonce = format!("{:032x}", u128::from_be_bytes(self.nonce));
        root.join(format!("o-{}", &nonce[..10]))
    }

    fn directory(&self, root: &Path) -> PathBuf {
        root.join(&self.id)
    }

    pub fn control(&self, root: &Path, control: Control) -> io::Result<ControlReply> {
        self.request_control(&mut connect_control(&self.socket(root))?, &control)
    }

    pub fn control_with_startup(
        &self,
        root: &Path,
        control: Control,
        startup: Option<&mut Option<Startup>>,
    ) -> io::Result<ControlReply> {
        if let Some(slot) = startup
            && let Some(link) = slot.take()
            && let Some(link) = link.pending(self, &control)
        {
            *slot = Some(link);
            return Ok(ControlReply::Status(Status::OwnerPending));
        }
        // A startup exchange cannot signal, even if its acknowledgment was lost.
        self.control(root, control)
    }

    fn request_control(
        &self,
        stream: &mut UnixStream,
        control: &Control,
    ) -> io::Result<ControlReply> {
        if !same_user(stream)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        stream.set_write_timeout(Some(CONTROL_TIMEOUT))?;
        send_frame(stream, &(self, control))?;
        let reader = ControlReader {
            stream,
            deadline: Instant::now() + CONTROL_TIMEOUT,
        };
        let (actual, reply): (Identity, ControlReply) =
            read_frame(&mut BufReader::new(reader.take(512)))?;
        if actual != *self {
            return Err(invalid("attempt control reply identity mismatch"));
        }
        Ok(reply)
    }

    #[cfg(any(target_os = "macos", test))]
    pub fn control_retired(&self, root: &Path) -> bool {
        matches!(
            fs::symlink_metadata(self.socket(root)),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        )
    }

    pub fn read_receipt(&self, root: &Path) -> io::Result<Option<AttemptResult>> {
        check_id(&self.id)?;
        let directory = self.directory(root);
        let file = match File::open(directory.join("receipt")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let (identity, result): (Identity, AttemptResult) = serde_json::from_reader(file)?;
        if identity != *self {
            return Err(invalid("attempt receipt identity mismatch"));
        }
        // A reader can see the rename before the owner's directory sync.
        File::open(directory)?.sync_all()?;
        Ok(Some(result))
    }
}

#[derive(Serialize, Deserialize)]
pub enum AttemptResult {
    NotLaunched,
    SpawnFailed(i32),
    Exited {
        outcome: Outcome,
        captures: [StreamCapture; 2],
        started_ms: u64,
        finished_ms: u64,
        cancel_requested: Option<TermAttempt>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_memory: Option<ObservedMemory>,
    },
}

#[derive(Serialize, Deserialize)]
pub enum Control {
    Status,
    Cancel,
}

#[derive(Serialize, Deserialize)]
pub enum ControlReply {
    Status(Status),
    Finishing,
}

pub struct Ready(UnixStream);

impl Ready {
    pub fn go(mut self) -> io::Result<Startup> {
        self.0.write_all(&[GO])?;
        Ok(Startup(self.0))
    }
}

pub struct Startup(UnixStream);

impl Startup {
    pub fn pending(mut self, identity: &Identity, control: &Control) -> Option<Self> {
        // Only the startup acknowledgment permits reuse. A failed or timed-out
        // exchange may still have a reply in flight, so drop the stream.
        matches!(
            identity.request_control(&mut self.0, control),
            Ok(ControlReply::Status(Status::OwnerPending))
        )
        .then_some(self)
    }
}

#[derive(Deserialize, Serialize)]
struct LaunchIdentity {
    #[serde(flatten)]
    identity: Identity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executable: Option<PathBuf>,
}

pub fn start(
    binary: &Path,
    root: &Path,
    permit: SpawnPermit,
    invocation: Invocation,
    executable: Option<PathBuf>,
) -> io::Result<(Child, io::Result<Ready>)> {
    let (id, nonce) = permit.into_identity();
    let identity = Identity { id, nonce };
    let (mut parent, owner) = UnixStream::pair()?;
    parent.set_read_timeout(Some(HANDOFF_TIMEOUT))?;
    parent.set_write_timeout(Some(HANDOFF_TIMEOUT))?;
    let mut command = Command::new(binary);
    command
        .arg(ENTRY)
        .current_dir(root)
        .env_clear()
        .stdin(Stdio::from(OwnedFd::from(owner)))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; the fork child is not a group leader.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    // Command retains the owner endpoint until dropped, including on error.
    drop(command);
    let ready = (|| {
        send_frame(
            &mut parent,
            &LaunchIdentity {
                identity,
                executable,
            },
        )?;
        send_frame(&mut parent, &invocation)?;
        let mut byte = [0];
        parent.read_exact(&mut byte)?;
        if byte != [READY] {
            return Err(invalid("attempt owner did not send READY"));
        }
        Ok(Ready(parent))
    })();
    // The grant holder can reap the child even if readiness failed.
    Ok((child, ready))
}

pub fn run() -> io::Result<()> {
    close_inherited_descriptors()?;
    require_waitable_children()?;
    let root = Path::new(".");
    storage::private_dir(root)?;

    // SAFETY: the internal entry uses fd 0 as its sole handoff socket, and no
    // Rust stdin reader is used. The fcntl verifies it exists before taking it
    // and restores CLOEXEC after the stdio remap across the first exec.
    let mut handoff = unsafe {
        if libc::fcntl(libc::STDIN_FILENO, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
            return Err(io::Error::last_os_error());
        }
        BufReader::new(UnixStream::from_raw_fd(libc::STDIN_FILENO))
    };
    if !same_user(handoff.get_ref())? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let LaunchIdentity {
        identity,
        executable,
    } = read_frame(&mut handoff)?;
    if executable.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(invalid("selected executable must be absolute"));
    }
    check_id(&identity.id)?;
    let Some(_grant) = storage::read_record(root, &identity.id)?.filter(|record| {
        matches!(record.phase, Phase::Granted)
            && record.release.is_none()
            && record.nonce == Some(identity.nonce)
    }) else {
        return Err(invalid("attempt owner requires a durable grant"));
    };
    #[cfg(target_os = "macos")]
    let mut observed_helpers = None;

    let directory = identity.directory(root);
    // Never reuse this directory. Even a second channel for the same durable
    // grant cannot acquire launch or receipt custody after the first owner.
    DirBuilder::new().mode(0o700).create(&directory)?;
    let directory_fd = File::open(&directory)?;
    let root_fd = File::open(root)?;
    root_fd.sync_all()?;
    let socket = identity.socket(root);
    // SAFETY: the owner is single-threaded until it launches the command.
    let mask = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(&socket);
    // SAFETY: restore the inherited mask before spawning the workload.
    unsafe { libc::umask(mask) };
    let listener = listener?;
    let socket = SocketPath(socket);
    listener.set_nonblocking(true)?;

    let prepared = prepare_launch(&mut handoff, root, &root_fd, &identity);
    let result = match prepared {
        Err(result) => {
            // Report failed readiness to the scheduler before writing the receipt.
            drop(handoff);
            result
        }
        Ok((invocation, files)) => {
            let spawned = thread::scope(|scope| {
                let (completed, notify) = UnixStream::pair().map_err(SpawnError::Rejected)?;
                let worker = thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        // EOF wakes the control loop even if the worker unwinds.
                        let _notify = notify;
                        Running::launch(invocation, executable.as_deref(), files)
                            .map(|running| (running, super::now_ms()))
                    })
                    .map_err(SpawnError::Rejected)?;
                // Keep fd 0 open throughout spawn. On Darwin, accepting from the
                // nonce listener while spawning could create an inheritable fd.
                let served = serve_launch(handoff.get_mut(), &identity, &completed);
                launch_result(served, worker.join())
            });
            drop(handoff);
            match spawned {
                Ok((mut running, started_ms)) => {
                    #[cfg(target_os = "macos")]
                    let mut helpers = _grant.boot.and_then(Sampler::new);
                    let result = run_until_finished(
                        &mut running,
                        |running| {
                            let (reaped, captures, cancel_requested) = running.finished()?;
                            Some(AttemptResult::Exited {
                                outcome: reaped.outcome,
                                observed_memory: reaped.observed_memory,
                                captures,
                                started_ms,
                                finished_ms: super::now_ms(),
                                cancel_requested,
                            })
                        },
                        |running| {
                            #[cfg(target_os = "macos")]
                            if let Some(sampler) = &mut helpers
                                && let Some(pgid) = running.observation_group()
                            {
                                sampler.poll(pgid);
                            }
                            serve_control(&listener, &identity, ControlState::Running(running));
                        },
                    );
                    #[cfg(target_os = "macos")]
                    {
                        observed_helpers = helpers.and_then(Sampler::finish);
                    }
                    result
                }
                Err(SpawnError::Rejected(error)) => {
                    AttemptResult::SpawnFailed(error.raw_os_error().unwrap_or(libc::EIO))
                }
                Err(SpawnError::Uncertain(error)) => return Err(error),
            }
        }
    };

    let receipt = directory.join("receipt");
    let data = serde_json::to_vec(&(&identity, result))?;
    // A slow durable write must not make a live, finishing owner look lost.
    thread::scope(|scope| {
        let publisher = thread::Builder::new().spawn_scoped(scope, || {
            while storage::replace(&directory_fd, &receipt, &data).is_err() {
                thread::sleep(Duration::from_secs(1));
            }
        })?;
        while !publisher.is_finished() {
            serve_control(&listener, &identity, ControlState::Finishing);
        }
        publisher
            .join()
            .map_err(|_| io::Error::other("attempt receipt publisher panicked"))
    })?;
    drop(listener);
    drop(socket);

    #[cfg(target_os = "macos")]
    if let Some(observed) = observed_helpers
        && let Ok(descriptor) = sidecar::reserve(&root_fd, &identity)
    {
        // Expiry commits before unlinking. If its unlink preceded reserve,
        // checking the job after reserve stops this writer from reviving it.
        let retained = storage::read_record(root, &identity.id).is_ok_and(|record| {
            record.is_some_and(|record| record.retains_observation(identity.nonce))
        });
        if retained {
            sidecar::publish(descriptor, &identity, &observed);
        } else {
            let _ = storage::unlink_helper_observation(&root_fd, &identity.id, identity.nonce);
        }
    }
    Ok(())
}

fn close_inherited_descriptors() -> io::Result<()> {
    let directory = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let mut inherited = Vec::new();
    for entry in fs::read_dir(directory)? {
        if let Some(fd) = entry?.file_name().to_str().and_then(|s| s.parse().ok())
            && fd > libc::STDERR_FILENO
        {
            inherited.push(fd);
        }
    }
    // The fresh, single-threaded owner only inherits its handoff and stdio.
    // The descriptor used to enumerate the list is already closed.
    for fd in inherited {
        loop {
            // SAFETY: no Rust object owns these inherited descriptors and no
            // other thread can reopen a descriptor before a retry.
            if unsafe { libc::close(fd) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EBADF) => break,
                Some(libc::EINTR) => continue,
                _ => return Err(error),
            }
        }
    }
    Ok(())
}

fn prepare_launch(
    handoff: &mut BufReader<UnixStream>,
    root: &Path,
    root_fd: &File,
    identity: &Identity,
) -> Result<(Invocation, [File; 2]), AttemptResult> {
    let mut invocation: Invocation = read_frame(handoff).map_err(|_| AttemptResult::NotLaunched)?;
    invocation
        .validate()
        .map_err(|_| AttemptResult::NotLaunched)?;

    let rejected =
        |error: io::Error| AttemptResult::SpawnFailed(error.raw_os_error().unwrap_or(libc::EIO));
    let files = storage::create_output(root, &identity.id).map_err(rejected)?;
    // A READY owner has durable capture locations. A slow filesystem sync
    // cannot leave a post-GO listener waiting for this preparation.
    let handoff_result = root_fd
        .sync_all()
        .map_err(rejected)
        .and_then(|()| send_ready(handoff).map_err(|_| AttemptResult::NotLaunched));
    if let Err(result) = handoff_result {
        drop(files);
        let _ = storage::prune_output(root, root_fd, &identity.id);
        return Err(result);
    }
    Ok((invocation, files))
}

fn send_ready(handoff: &mut BufReader<UnixStream>) -> io::Result<()> {
    handoff.get_mut().write_all(&[READY])?;
    let mut byte = [0];
    // The issuer sends GO only after READY. Read the byte directly so the
    // framed startup protocol begins with no buffered bytes.
    handoff.get_mut().read_exact(&mut byte)?;
    if byte != [GO] {
        return Err(invalid("attempt owner expected GO"));
    }
    Ok(())
}

struct SocketPath(PathBuf);

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn launch_result<T>(
    served: io::Result<()>,
    joined: thread::Result<Result<T, SpawnError>>,
) -> Result<T, SpawnError> {
    if let Err(error) = served {
        // A lost control path does not undo a completed spawn or rejection.
        let _ = writeln!(
            io::stderr().lock(),
            "chill: launch control unavailable: {error}"
        );
    }
    joined.map_err(|_| SpawnError::Uncertain(io::Error::other("attempt launch worker panicked")))?
}

enum ControlState<'a> {
    Launching,
    Running(&'a mut Running),
    Finishing,
}

impl ControlState<'_> {
    fn reply(self, control: Control) -> ControlReply {
        match self {
            // Cancel has no signal target yet. Return the current status and let
            // callers retry once the owner has the child.
            Self::Launching => ControlReply::Status(Status::OwnerPending),
            Self::Running(running) => {
                if matches!(control, Control::Cancel) {
                    running.cancel();
                }
                ControlReply::Status(running.status())
            }
            Self::Finishing => ControlReply::Finishing,
        }
    }
}

fn run_until_finished<T, R>(
    running: &mut T,
    mut finished: impl FnMut(&mut T) -> Option<R>,
    mut serve: impl FnMut(&mut T),
) -> R {
    loop {
        if let Some(result) = finished(running) {
            return result;
        }
        serve(running);
    }
}

fn serve_launch(
    handoff: &mut UnixStream,
    identity: &Identity,
    completed: &UnixStream,
) -> io::Result<()> {
    let mut events = [handoff.as_raw_fd(), completed.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    loop {
        // SAFETY: both descriptors stay open here and the array holds two pollfds.
        if unsafe { libc::poll(events.as_mut_ptr(), 2, -1) } == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if events[1].revents != 0 {
            return Ok(());
        }
        if events[0].revents & libc::POLLIN == 0 {
            return Err(io::Error::other("attempt startup control unavailable"));
        }
        exchange(handoff, identity, ControlState::Launching)?;
    }
}

fn serve_control(listener: &UnixListener, identity: &Identity, state: ControlState<'_>) {
    if matches!(wait_readable(listener.as_raw_fd(), POLL_INTERVAL), Ok(true))
        && let Ok((mut stream, _)) = listener.accept()
    {
        let _ = exchange(&mut stream, identity, state);
    }
}

fn wait_readable(fd: libc::c_int, interval: Duration) -> io::Result<bool> {
    let mut event = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: event is a valid one-element array for poll.
    match unsafe { libc::poll(&mut event, 1, interval.as_millis().max(1) as libc::c_int) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Ok(false),
        _ => Ok(true),
    }
}

fn exchange(
    stream: &mut UnixStream,
    identity: &Identity,
    state: ControlState<'_>,
) -> io::Result<()> {
    if !same_user(stream)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(CONTROL_TIMEOUT))?;
    let reader = ControlReader {
        stream,
        deadline: Instant::now() + CONTROL_TIMEOUT,
    };
    let (target, control): (Identity, Control) = read_frame(&mut BufReader::new(reader.take(256)))?;
    if target != *identity {
        return Err(invalid("attempt control identity mismatch"));
    }
    let reply = state.reply(control);
    send_frame(stream, &(identity, reply))
}

struct ControlReader<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Read for ControlReader<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let fd = self.stream.as_raw_fd();
            if remaining.is_zero() || !wait_readable(fd, remaining)? {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // Darwin can reject a timeout setsockopt after peer close even
            // while a complete reply remains readable in the socket buffer.
            // SAFETY: data is valid for writes of up to its length.
            let count =
                unsafe { libc::recv(fd, data.as_mut_ptr().cast(), data.len(), libc::MSG_DONTWAIT) };
            if count >= 0 {
                return Ok(count as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(error);
            }
        }
    }
}

fn connect_control(path: &Path) -> io::Result<UnixStream> {
    let name = path.as_os_str().as_bytes();
    // SAFETY: zero initializes the address padding and pathname terminator.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if name.len() >= address.sun_path.len() || name.contains(&0) {
        return Err(invalid("invalid attempt socket path"));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dest, &byte) in address.sun_path.iter_mut().zip(name) {
        *dest = byte as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }

    // SAFETY: requested a Unix stream socket with no external pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the new descriptor is exclusively owned by this stream.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // The scheduler is the only launcher. Set CLOEXEC before it can spawn again.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // A stopped owner can fill its accept backlog. Connecting must never pin the actor.
    stream.set_nonblocking(true)?;
    // SAFETY: address and length cover the initialized Unix socket address.
    if unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) } == -1 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn same_user(stream: &UnixStream) -> io::Result<bool> {
    // SAFETY: geteuid takes no arguments.
    Ok(peer_credentials(stream)?.0 == Some(unsafe { libc::geteuid() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn completion_between_status_and_cancel_leaves_cancel_to_finishing() {
        enum Event {
            Pending,
            Request(Control),
            Exited(Outcome),
        }

        let mut events = VecDeque::from([
            Event::Pending,
            Event::Request(Control::Status),
            Event::Exited(Outcome::Exit(23)),
            Event::Request(Control::Cancel),
        ]);
        let outcome = run_until_finished(
            &mut events,
            |events| match events.pop_front() {
                Some(Event::Pending) => None,
                Some(Event::Exited(outcome)) => Some(outcome),
                _ => panic!("completion must be checked before serving a request"),
            },
            |events| {
                assert!(matches!(
                    events.pop_front(),
                    Some(Event::Request(Control::Status))
                ));
            },
        );
        assert!(matches!(outcome, Outcome::Exit(23)));
        let Some(Event::Request(cancel @ Control::Cancel)) = events.pop_front() else {
            panic!("cancel must still be pending after normal completion");
        };
        assert!(matches!(
            ControlState::Finishing.reply(cancel),
            ControlReply::Finishing
        ));
    }

    #[test]
    fn failed_control_service_keeps_the_joined_launch_result() {
        let failed_service = || Err(io::Error::other("control listener failed"));
        thread::scope(|scope| {
            let known = scope.spawn(|| Ok(Box::new(42)));
            assert!(
                matches!(launch_result(failed_service(), known.join()), Ok(value) if *value == 42)
            );

            let rejected = scope.spawn(|| {
                Err::<(), _>(SpawnError::Rejected(io::Error::from_raw_os_error(
                    libc::ENOENT,
                )))
            });
            assert!(matches!(
                launch_result(failed_service(), rejected.join()),
                Err(SpawnError::Rejected(error)) if error.raw_os_error() == Some(libc::ENOENT)
            ));
        });
    }

    fn test_identity() -> Identity {
        Identity {
            id: "a".repeat(32),
            nonce: [0; 16],
        }
    }

    #[test]
    fn launch_pending_answers_status_and_cancel_on_the_ready_stream() {
        let identity = test_identity();
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let listener = UnixListener::bind(identity.socket(root.path())).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (mut issuer, owner) = UnixStream::pair().unwrap();
        issuer.set_read_timeout(Some(CONTROL_TIMEOUT)).unwrap();
        let (completed, notify) = UnixStream::pair().unwrap();
        thread::scope(|scope| {
            let notify = notify;
            let owner_identity = &identity;
            let control = scope.spawn(move || {
                let mut handoff = BufReader::new(owner);
                send_ready(&mut handoff)?;
                serve_launch(handoff.get_mut(), owner_identity, &completed)
            });
            let mut byte = [0];
            issuer.read_exact(&mut byte).unwrap();
            assert_eq!(byte, [READY]);
            let mut startup = Some(Ready(issuer).go().unwrap());
            for request in [Control::Status, Control::Cancel] {
                let reply = identity
                    .control_with_startup(root.path(), request, Some(&mut startup))
                    .unwrap();
                assert!(matches!(reply, ControlReply::Status(Status::OwnerPending)));
                assert!(startup.is_some());
            }
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
            drop(notify);
            control.join().unwrap().unwrap();
        });
    }

    #[test]
    fn a_broken_startup_link_allows_one_nonce_fallback() {
        let identity = test_identity();
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let listener = UnixListener::bind(identity.socket(root.path())).unwrap();
        listener.set_nonblocking(true).unwrap();
        for acknowledge in [true, false] {
            let (issuer, mut owner) = UnixStream::pair().unwrap();
            owner
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            thread::scope(|scope| {
                let startup_peer = scope.spawn(move || {
                    if !acknowledge {
                        let _: (Identity, Control) =
                            read_frame(&mut BufReader::new(&mut owner)).unwrap();
                        send_frame(&mut owner, &"not an owner reply").unwrap();
                    }
                });
                let fallback_peer = scope.spawn(|| {
                    assert!(wait_readable(listener.as_raw_fd(), Duration::from_secs(1)).unwrap());
                    let (mut stream, _) = listener.accept().unwrap();
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let (id, request): (Identity, Control) =
                        read_frame(&mut BufReader::new(&mut stream)).unwrap();
                    assert!(id == identity && matches!(request, Control::Cancel));
                    if acknowledge {
                        send_frame(&mut stream, &(&identity, ControlReply::Finishing)).unwrap();
                    } else {
                        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
                    }
                });

                let mut startup = Some(Startup(issuer));
                let result =
                    identity.control_with_startup(root.path(), Control::Cancel, Some(&mut startup));
                if acknowledge {
                    assert!(matches!(result, Ok(ControlReply::Finishing)));
                } else {
                    assert!(
                        matches!(result, Err(error) if error.kind() == io::ErrorKind::TimedOut)
                    );
                }
                assert!(startup.is_none());
                startup_peer.join().unwrap();
                fallback_peer.join().unwrap();
                assert!(
                    matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
                );
            });
        }
    }

    #[test]
    fn launch_completion_wakes_without_a_control_request() {
        let (_issuer, mut owner) = UnixStream::pair().unwrap();
        let (completed, notify) = UnixStream::pair().unwrap();
        for stream in [&completed, &notify] {
            // SAFETY: the stream remains open and F_GETFD takes no third argument.
            let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        }
        thread::scope(|scope| {
            scope.spawn(|| drop(notify));
            serve_launch(&mut owner, &test_identity(), &completed).unwrap();
        });
    }

    #[test]
    fn startup_disconnect_stops_service_without_a_completion_event() {
        let (issuer, mut owner) = UnixStream::pair().unwrap();
        let (completed, _notify) = UnixStream::pair().unwrap();
        drop(issuer);
        assert!(serve_launch(&mut owner, &test_identity(), &completed).is_err());
    }

    #[test]
    fn a_partial_startup_reply_never_returns_a_reusable_stream() {
        let (issuer, mut owner) = UnixStream::pair().unwrap();
        owner.set_read_timeout(Some(CONTROL_TIMEOUT)).unwrap();
        thread::scope(|scope| {
            let peer = scope.spawn(move || {
                let mut reader = BufReader::new(&mut owner);
                let _: (Identity, Control) = read_frame(&mut reader).unwrap();
                owner.write_all(b"[").unwrap();
                // The issuer must close the stream rather than sending a second request.
                owner
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                assert_eq!(owner.read(&mut [0]).unwrap(), 0);
            });
            assert!(
                Startup(issuer)
                    .pending(&test_identity(), &Control::Status)
                    .is_none()
            );
            peer.join().unwrap();
        });
    }

    #[test]
    fn reads_buffered_reply_after_owner_closes() {
        let (client, mut owner) = UnixStream::pair().unwrap();
        send_frame(&mut owner, &Control::Status).unwrap();
        drop(owner);
        let reader = ControlReader {
            stream: &client,
            deadline: Instant::now() + CONTROL_TIMEOUT,
        };
        let response: Control = read_frame(&mut BufReader::new(reader)).unwrap();
        assert!(matches!(response, Control::Status));
    }
}
