use std::{
    fs,
    io::{self, BufReader},
    os::unix::{
        fs::FileTypeExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::mpsc::{self, Sender},
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    caller::Caller,
    execution::require_waitable_children,
    protocol::{Reply, Request, peer_credentials, read_frame, send_frame},
    scheduler::{Mail, Scheduler},
    storage::Storage,
};

pub const SOCKET: &str = "control.sock";
pub const TIMEOUT: Duration = Duration::from_secs(10);

pub fn serve(root: &Path) -> io::Result<()> {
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
    thread::Builder::new().spawn(move || listen(listener, sender))?;
    let error = scheduler.run(receiver).unwrap_err();
    eprintln!("chill: scheduler stopped: {error}");
    // Keep the singleton lock until the OS closes the listener and terminates its workers.
    std::process::exit(125);
}

fn listen(listener: UnixListener, sender: Sender<Mail>) {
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
            let sender = sender.clone();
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
