use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
    thread::{self, JoinHandle},
};

use crate::protocol::{Capture, Invocation, Status, TermAttempt};

#[path = "execution/attempt_owner.rs"]
pub mod attempt_owner;
#[cfg(any(target_os = "macos", test))]
#[path = "execution/helper_observation.rs"]
pub mod helper_observation;
#[path = "execution/owned_group.rs"]
mod owned_group;
use owned_group::{OwnedGroup, ReapedLeader};

const OUTPUT_LIMIT: u64 = 4 * 1024 * 1024;

pub enum SpawnError {
    Rejected(io::Error),
    Uncertain(io::Error),
}

pub struct Running {
    group: OwnedGroup,
    captures: Captures,
}

enum Captures {
    Draining([JoinHandle<Option<StreamCapture>>; 2]),
    Drained([StreamCapture; 2]),
    Unconfirmed,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct StreamCapture {
    pub seen: u64,
    pub kept: u64,
    pub state: Capture,
}

pub fn require_waitable_children() -> io::Result<()> {
    owned_group::require_waitable_children()
}

impl Running {
    fn launch(
        invocation: Invocation,
        executable: Option<&Path>,
        [out, err]: [File; 2],
    ) -> Result<Self, SpawnError> {
        let mut args = invocation.argv.into_iter().map(OsString::from_vec);
        let program = args.next().expect("validation requires a program");
        let cwd = Path::new(OsStr::from_bytes(&invocation.cwd));
        let mut command = if let Some(executable) = executable {
            let mut command = Command::new(executable);
            command.arg0(program);
            command
        } else if program.as_bytes().contains(&b'/') {
            let mut command = Command::new(cwd.join(&program));
            command.arg0(program);
            command
        } else {
            Command::new(program)
        };
        let mut child = command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(
                invocation
                    .env
                    .into_iter()
                    .map(|(key, value)| (OsString::from_vec(key), OsString::from_vec(value))),
            )
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(SpawnError::Rejected)?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let captures = [
            capture(stdout, out).map_err(SpawnError::Uncertain)?,
            capture(stderr, err).map_err(SpawnError::Uncertain)?,
        ];
        Ok(Self {
            group: OwnedGroup::new(child),
            captures: Captures::Draining(captures),
        })
    }

    #[cfg(target_os = "macos")]
    fn observation_group(&self) -> Option<libc::pid_t> {
        self.group.observation_group()
    }

    pub fn status(&self) -> Status {
        self.group.status()
    }

    pub fn cancel(&mut self) {
        self.group.cancel();
    }

    fn finished(&mut self) -> Option<(ReapedLeader, [StreamCapture; 2], Option<TermAttempt>)> {
        if matches!(&self.captures, Captures::Draining(workers) if workers.iter().all(JoinHandle::is_finished))
        {
            let Captures::Draining(workers) =
                std::mem::replace(&mut self.captures, Captures::Unconfirmed)
            else {
                unreachable!("both capture workers just finished");
            };
            match workers.map(|worker| worker.join().ok().flatten()) {
                [Some(out), Some(err)] => self.captures = Captures::Drained([out, err]),
                _ => eprintln!("chill: capture drain unconfirmed; slot held"),
            }
        }
        let Captures::Drained(capture) = self.captures else {
            return None;
        };
        Some((self.group.finished()?, capture, self.group.term_attempt()))
    }
}

fn capture(
    source: impl Read + Send + 'static,
    mut file: File,
) -> io::Result<JoinHandle<Option<StreamCapture>>> {
    thread::Builder::new().spawn(move || {
        let (seen, mut state) = drain_output(source, &mut file)?;
        if file.sync_all().is_err() {
            state = Capture::Incomplete;
        }
        Some(StreamCapture {
            seen,
            kept: file.metadata().ok()?.len(),
            state,
        })
    })
}

fn drain_output(mut source: impl Read, mut target: impl Write) -> Option<(u64, Capture)> {
    let mut prefix = (&mut source).take(OUTPUT_LIMIT);
    let retained = io::copy(&mut prefix, &mut target);
    let prefix_seen = OUTPUT_LIMIT - prefix.limit();
    // Keep the child pipe open and drain it even if writing to the capture file failed.
    let remaining = io::copy(&mut source, &mut io::sink()).ok()?;
    let state = match (retained, remaining) {
        (Ok(_), 0) => Capture::Complete,
        (Ok(_), _) => Capture::Truncated,
        (Err(_), _) => Capture::Incomplete,
    };
    Some((prefix_seen + remaining, state))
}

pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::{Capture, drain_output};
    use std::io::{self, Cursor, Write};

    #[test]
    fn drains_entire_stream_after_a_write_error() {
        struct FullDisk;
        impl Write for FullDisk {
            fn write(&mut self, _data: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut stream = Cursor::new(vec![b'x'; 128 * 1024]);
        assert!(matches!(
            drain_output(&mut stream, FullDisk),
            Some((131072, Capture::Incomplete))
        ));
        assert_eq!(stream.position(), stream.get_ref().len() as u64);
    }
}
