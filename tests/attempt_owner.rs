#![allow(
    dead_code,
    reason = "the fixture imports the binary's internal launch path"
)]

#[path = "../src/execution.rs"]
mod execution;
#[path = "../src/protocol.rs"]
mod protocol;
#[path = "../src/recovery.rs"]
mod recovery;
#[path = "../src/storage.rs"]
mod storage;

use std::{
    fs::{self, File},
    io::{self, BufReader},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use execution::attempt_owner::{AttemptResult, Control, ControlReply, Identity, start};
use protocol::{Capture, Invocation, Outcome, Phase, Status, TermAttempt, read_frame, send_frame};
use storage::{Record, Storage};

const BIN: &str = env!("CARGO_BIN_EXE_chill");
const ID: &str = "1234567890abcdef1234567890abcdef";
const CUT: &str = "WC_TEST_OWNER_CUT";
const SENTINEL: &str = "WC_TEST_OWNER_SENTINEL";
const CAP: usize = 4 * 1024 * 1024;
const WORK: &str = r#"
import errno, fcntl, os, signal, sys, time
for fd in [*range(3, 256), int(sys.argv[1])]:
    try: os.fstat(fd)
    except OSError as e: assert e.errno == errno.EBADF
    else: raise AssertionError(('inherited fd', fd))
assert os.getpgrp() == os.getpid()
lease = open('workload-lease', 'w')
fcntl.flock(lease, fcntl.LOCK_EX)
with open('starts', 'a') as file:
    file.write(f'{os.getpid()} {os.getsid(0)}\n')
signal.signal(signal.SIGTERM, lambda *_: open('terms', 'ab').write(b'T'))
os.write(1, b'out\n')
os.write(2, b'err\n')
open('running', 'w').close()
deadline = time.monotonic() + 8
while not os.path.exists('gate'):
    if time.monotonic() >= deadline: raise SystemExit(96)
    time.sleep(0.01)
for fd, byte in [(1, b'O'), (2, b'E')]:
    for _ in range(65):
        data = memoryview(byte * 65536)
        while data: data = data[os.write(fd, data):]
open('effect', 'w').write('complete')
raise SystemExit(41)
"#;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn identity(root: &Path) -> Identity {
    Identity {
        id: ID.into(),
        nonce: storage::read_record(root, ID)
            .unwrap()
            .unwrap()
            .nonce
            .unwrap(),
    }
}

#[track_caller]
fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "fixture timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

fn control(root: &Path, target: &Identity, op: Control) -> io::Result<ControlReply> {
    let mut stream = UnixStream::connect(identity(root).socket(root))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    send_frame(&mut stream, &(target, op))?;
    let (actual, reply): (Identity, ControlReply) = read_frame(&mut BufReader::new(stream))?;
    assert_eq!(actual, *target);
    Ok(reply)
}

fn process_exited(pid: u32) -> Option<()> {
    let output = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout);
    (state.trim_start().starts_with('Z')
        || (output.status.code() == Some(1) && state.trim().is_empty() && output.stderr.is_empty()))
    .then_some(())
}

struct Launcher(Child);

impl Drop for Launcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn launches_in_fixture_subprocess() {
    let Some(cut) = std::env::var_os(CUT) else {
        return;
    };
    let inherited = std::env::var(SENTINEL).unwrap().parse().unwrap();
    // SAFETY: the parent passed this open descriptor explicitly to this test process.
    let sentinel = unsafe { OwnedFd::from_raw_fd(inherited) };
    let root = std::env::current_dir().unwrap();
    let storage = Storage::lock(&root).unwrap();
    let mut record = Record {
        phase: Phase::Queued,
        owner: None,
        boot: None,
        release: None,
        release_boot: None,
        nonce: None,
        paired_grant: None,
        fingerprint: String::new(),
        audit: Some(protocol::Audit {
            slot_occupied: true,
            submitted_ms: 0,
            granted_ms: None,
            started_ms: None,
            finished_ms: None,
            admission_preview: None,
            observed_memory: None,
            second_slot_advice: None,
        }),
    };
    let permit = storage.grant(ID, &mut record, 1, None).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let executable = (cut == "after-go").then(|| {
        std::env::split_paths(&path)
            .map(|directory| directory.join("python3"))
            .find(|program| {
                program
                    .metadata()
                    .is_ok_and(|file| file.mode() & 0o111 != 0 && file.is_file())
            })
            .expect("fixture Python must be installed")
            .canonicalize()
            .unwrap()
    });
    let invocation = Invocation {
        cwd: root.as_os_str().as_encoded_bytes().to_vec(),
        argv: vec![
            b"python3".to_vec(),
            b"-c".to_vec(),
            WORK.as_bytes().to_vec(),
            inherited.to_string().into_bytes(),
        ],
        env: vec![(
            b"PATH".to_vec(),
            if executable.is_some() {
                // Only the selected executable can satisfy this launch.
                root.join("empty-search")
                    .into_os_string()
                    .into_encoded_bytes()
            } else {
                path.into_encoded_bytes()
            },
        )],
    };
    let (mut owner, ready) = start(Path::new(BIN), &root, permit, invocation, executable).unwrap();
    let ready = ready.unwrap();
    drop(sentinel);
    fs::write("owner-ready", owner.id().to_string()).unwrap();
    if cut != "before-go" {
        ready.go().unwrap();
        let status = owner.wait().unwrap();
        if cut == "owner-loss" {
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        } else {
            assert!(status.success(), "owner failed: {status}");
        }
    } else {
        // Keep the real handoff open until the launcher is killed.
        thread::sleep(Duration::from_secs(8));
        drop(ready);
        assert!(owner.wait().unwrap().success());
    }
}

#[test]
fn owner_receipt_survives_launcher_kill_and_reconstructs_both_captures() {
    for cut in ["before-go", "after-go", "owner-loss"] {
        eprintln!("attempt owner cut: {cut}");
        let temp = tempfile::Builder::new()
            .prefix("wc-owner-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = temp.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        let sentinel_path = root.join("inherited-sentinel");
        let mut launcher = {
            let sentinel = File::create(&sentinel_path).unwrap();
            sentinel.lock().unwrap();
            // SAFETY: duplicate the fixture's open file to an intentionally high fd.
            let raw = unsafe { libc::fcntl(sentinel.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 256) };
            assert!(raw >= 256, "{}", io::Error::last_os_error());
            // SAFETY: fcntl transferred ownership of the duplicate.
            let ambient = unsafe { OwnedFd::from_raw_fd(raw) };
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "launches_in_fixture_subprocess"])
                .env(CUT, cut)
                .env(SENTINEL, raw.to_string())
                .current_dir(root);
            // SAFETY: this post-fork callback uses only async-signal-safe fcntl.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(raw, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let launcher = Launcher(command.spawn().unwrap());
            drop(ambient);
            launcher
        };
        let owner: u32 = until(|| {
            fs::read_to_string(root.join("owner-ready"))
                .ok()?
                .parse()
                .ok()
        });
        let lease = File::open(&sentinel_path).unwrap();
        assert!(
            lease.try_lock().is_ok(),
            "ready owner retained the unrelated fixture lock before GO"
        );
        assert_eq!(
            fs::metadata(identity(root).socket(root)).unwrap().mode() & 0o777,
            0o700
        );
        if cut == "before-go" {
            for suffix in ["out", "err"] {
                assert_eq!(
                    fs::metadata(root.join(format!("{ID}.{suffix}")))
                        .unwrap()
                        .len(),
                    0
                );
            }
            assert!(!root.join("starts").exists());
            let mut impostor = UnixStream::connect(identity(root).socket(root)).unwrap();
            send_frame(&mut impostor, &(&identity(root), "GO")).unwrap();
        } else {
            until(|| {
                assert!(
                    launcher.0.try_wait().unwrap().is_none(),
                    "launcher exited before fixture workload reported running at {cut}: {}",
                    fs::read_to_string(root.join(format!("{ID}.err"))).unwrap_or_default()
                );
                root.join("running").exists().then_some(())
            });
        }
        if cut == "owner-loss" {
            let ControlReply::Status(Status::Running { pid }) =
                control(root, &identity(root), Control::Status).unwrap()
            else {
                panic!("owner did not report the fixture workload");
            };
            // SAFETY: this is the fixture owner launched and still waited on by our child.
            assert_eq!(
                unsafe { libc::kill(owner as libc::pid_t, libc::SIGKILL) },
                0
            );
            assert!(until(|| launcher.0.try_wait().unwrap()).success());
            fs::write(root.join("gate"), []).unwrap();
            let workload_lease = File::open(root.join("workload-lease")).unwrap();
            until(|| workload_lease.try_lock().ok());
            until(|| process_exited(pid));
            assert!(identity(root).read_receipt(root).unwrap().is_none());
            assert!(control(root, &identity(root), Control::Cancel).is_err());
            continue;
        }
        launcher.0.kill().unwrap();
        assert_eq!(launcher.0.wait().unwrap().signal(), Some(libc::SIGKILL));
        let _lock = Storage::lock(root).unwrap();
        if cut == "after-go" {
            // A peer that never finishes its frame cannot hold the owner indefinitely.
            let _stalled = UnixStream::connect(identity(root).socket(root)).unwrap();
            let mut stale = identity(root);
            stale.nonce[15] ^= 1; // Same short locator, different exact identity.
            assert!(control(root, &stale, Control::Cancel).is_err());
            for _ in 0..2 {
                assert!(matches!(
                    control(root, &identity(root), Control::Status).unwrap(),
                    ControlReply::Status(Status::Running { .. })
                ));
            }
            for _ in 0..2 {
                assert!(matches!(
                    control(root, &identity(root), Control::Cancel).unwrap(),
                    ControlReply::Status(Status::Cancelling {
                        signalled: true,
                        ..
                    })
                ));
                until(|| fs::read(root.join("terms")).ok());
            }
        }
        assert!(!root.join("effect").exists());
        fs::write(root.join("gate"), []).unwrap();
        let result = until(|| identity(root).read_receipt(root).unwrap());
        until(|| (!identity(root).socket(root).exists()).then_some(()));
        until(|| process_exited(owner));
        assert!(control(root, &identity(root), Control::Cancel).is_err());
        if cut == "before-go" {
            assert!(matches!(result, AttemptResult::NotLaunched));
            assert!(!root.join("starts").exists());
            for suffix in ["out", "err"] {
                assert!(!root.join(format!("{ID}.{suffix}")).exists());
            }
            continue;
        }
        let mut stale = identity(root);
        stale.nonce[15] ^= 1;
        assert!(stale.read_receipt(root).is_err());
        let AttemptResult::Exited {
            outcome: Outcome::Exit(41),
            captures,
            cancel_requested: Some(TermAttempt::Accepted),
            ..
        } = result
        else {
            panic!("expected exit 41 and one TERM intent")
        };
        // Older owners wrote this same receipt shape without observed memory.
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(ID).join("receipt")).unwrap()).unwrap();
        legacy[1]["Exited"]
            .as_object_mut()
            .unwrap()
            .remove("observed_memory");
        let (_, older): (Identity, AttemptResult) = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            older,
            AttemptResult::Exited {
                outcome: Outcome::Exit(41),
                observed_memory: None,
                ..
            }
        ));
        let starts = fs::read_to_string(root.join("starts")).unwrap();
        assert_eq!(starts.lines().count(), 1);
        assert_eq!(starts.split_whitespace().nth(1).unwrap(), owner.to_string());
        assert_eq!(fs::read(root.join("terms")).unwrap(), b"T");
        assert_eq!(fs::read(root.join("effect")).unwrap(), b"complete");
        for (index, (suffix, prefix, fill)) in [("out", b"out\n", b'O'), ("err", b"err\n", b'E')]
            .into_iter()
            .enumerate()
        {
            let output = fs::read(root.join(format!("{ID}.{suffix}"))).unwrap();
            assert_eq!(output.len(), CAP);
            assert_eq!(&output[..4], prefix);
            assert!(output[4..].iter().all(|byte| *byte == fill));
            assert_eq!(captures[index].seen, 4 + 65 * 65536);
            assert_eq!(captures[index].kept, CAP as u64);
            assert!(matches!(captures[index].state, Capture::Truncated));
        }
    }
}
