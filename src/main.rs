mod admission_preview;
mod caller;
mod client;
mod execution;
mod head_admission;
mod history;
mod host_memory;
mod incident;
mod overlap;
mod pressure_monitor;
mod pressure_report;
mod protocol;
mod recovery;
mod scheduler;
mod server;
#[cfg(target_os = "macos")]
mod service;
mod storage;

use std::{env, io, path::PathBuf, process};

const STATE_DIR: &str = "CHILL_STATE_DIR";
const LEGACY_STATE_DIR: &str = "WORKSTATION_COORDINATOR_STATE_DIR";
const USAGE: &str = "chill serve
chill serve --experimental-pressure-monitor
chill incident [--attempt-report FILE | --job ID]
chill service pause|resume|status (macOS also supports install|remove)
chill submit|run (--key-file PATH | --key ID) [--owner LABEL] -- COMMAND [ARG ...]
chill run -- COMMAND [ARG ...]
chill status [ID | --key-file PATH | --recent]
chill wait|cancel (ID | --key-file PATH)
chill release ID OFFER

Set CHILL_STATE_DIR to an existing owner-private directory.";

fn main() {
    match dispatch() {
        Ok(code) => process::exit(code),
        Err(error) => {
            eprintln!("chill: {error}");
            process::exit(125);
        }
    }
}

fn dispatch() -> io::Result<i32> {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    if command
        .as_deref()
        .is_some_and(|arg| arg == execution::attempt_owner::ENTRY)
    {
        if args.next().is_some() {
            return Err(invalid(USAGE));
        }
        return execution::attempt_owner::run().map(|()| 0);
    }
    if command.as_deref().is_none_or(|arg| arg == "--help") {
        println!("{USAGE}");
        return Ok(0);
    }
    if command
        .as_deref()
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let current = env::var_os(STATE_DIR).map(PathBuf::from);
    let legacy = env::var_os(LEGACY_STATE_DIR).map(PathBuf::from);
    let root = match (current, legacy) {
        (Some(current), Some(legacy)) if current != legacy => {
            if !matches!(
                (current.canonicalize(), legacy.canonicalize()),
                (Ok(current), Ok(legacy)) if current == legacy
            ) {
                return Err(invalid(format!(
                    "{STATE_DIR} and {LEGACY_STATE_DIR} must name the same queue when both are set"
                )));
            }
            current
        }
        (Some(root), _) | (_, Some(root)) => root,
        (None, None) => return Err(invalid(USAGE)),
    };
    let args = args.collect::<Vec<_>>();
    match command.as_deref().and_then(|value| value.to_str()) {
        Some("serve") => match args.as_slice() {
            [] => server::serve(&root, false).map(|()| 0),
            [option] if option == "--experimental-pressure-monitor" => {
                server::serve(&root, true).map(|()| 0)
            }
            _ => Err(invalid(USAGE)),
        },
        #[cfg(target_os = "macos")]
        Some("service") => service::handle(&root, &args),
        #[cfg(not(target_os = "macos"))]
        Some("service") => client::service(&root, &args),
        Some("submit") => client::submit(&root, args, false),
        Some("run") => client::submit(&root, args, true),
        Some("wait") => client::observe(&root, &args, true),
        Some("status") => client::observe(&root, &args, false),
        Some("incident") => incident::incident(&root, &args),
        Some("cancel") => client::cancel(&root, &args),
        Some("release") => client::release(&root, &args),
        _ => Err(invalid(USAGE)),
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
