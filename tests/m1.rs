use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::PermissionsExt,
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_chill");
const ENV: &str = "CHILL_STATE_DIR";

#[test]
fn pressure_report_is_opt_in_and_historical() {
    let mut fixture = Fixture::new();
    let report_path = fixture.path("pressure/monitor.json");
    assert!(!report_path.exists());
    fixture.submit("pressure-existing", "printf existing");
    assert_eq!(
        successful_text(fixture.wait("pressure-existing")),
        "existing"
    );
    fixture.stop();
    let read_report = || {
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap();
        report
    };
    let option = ["--experimental-pressure-monitor"];
    fixture.start_with_args(Path::new(BIN), &option);
    until(|| report_path.is_file());
    let report = read_report();
    assert_eq!(report["basis"], "historical_observation");
    assert_eq!(report["verified_present_health"], false);
    assert!(
        successful_text(fixture.command().arg("status").output().unwrap())
            .trim()
            .is_empty()
    );
    fixture.stop();
    let persisted = fs::read(&report_path).unwrap();
    assert_eq!(read_report()["verified_present_health"], false);
    let interrupted_write = fixture.path("pressure/.record-a8B32f");
    fs::write(&interrupted_write, b"incomplete observations").unwrap();
    let unrelated = fixture.path("pressure/.record-interrupted");
    fs::write(&unrelated, b"unrelated file").unwrap();
    let link = fixture.path("pressure/.record-Xy987z");
    std::os::unix::fs::symlink(&unrelated, &link).unwrap();
    let directory = fixture.path("pressure/.record-Cd456e");
    fs::create_dir(&directory).unwrap();

    fixture.start();
    assert_eq!(
        successful_text(fixture.wait("pressure-existing")),
        "existing"
    );
    fixture.stop();
    assert_eq!(fs::read(&report_path).unwrap(), persisted);
    assert_eq!(
        fs::read(&interrupted_write).unwrap(),
        b"incomplete observations"
    );

    fixture.start_with_args(Path::new(BIN), &option);
    until(|| read_report()["monitor_epoch"] != report["monitor_epoch"]);
    assert!(
        !interrupted_write.exists(),
        "monitored restart kept an abandoned staging file"
    );
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated file");
    assert_eq!(fs::read_link(&link).unwrap(), unrelated);
    assert!(directory.is_dir());
    let restarted_report = read_report();
    assert_eq!(restarted_report["verified_present_health"], false);
    assert_eq!(restarted_report["events"][0], report["events"][0]);
    assert_eq!(
        successful_text(fixture.wait("pressure-existing")),
        "existing"
    );
}

#[test]
fn pressure_init_failure_emits_one_sanitized_diagnostic_and_serves_queue() {
    let mut fixture = Fixture::stopped();
    let invalid_path = fixture.path("pressure");
    fs::write(&invalid_path, b"not a report directory").unwrap();
    let stderr = fixture.path("stderr.log");
    fixture.daemon = Some(
        fixture
            .command()
            .args(["serve", "--experimental-pressure-monitor"])
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    until(|| UnixStream::connect(fixture.path("control.sock")).is_ok());

    fixture.submit("after-monitor-failure", "printf surviving");
    assert_eq!(
        successful_text(fixture.wait("after-monitor-failure")),
        "surviving"
    );
    let message = "chill: pressure monitor initialization failed (directory)\n";
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::metadata(&stderr).unwrap().len() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read_to_string(&stderr).unwrap(),
        message,
        "expected one sanitized initialization diagnostic"
    );
    assert!(!fixture.path("pressure/monitor.json").exists());
}

struct Fixture {
    root: tempfile::TempDir,
    daemon: Option<Child>,
}

impl Fixture {
    fn new() -> Self {
        let mut fixture = Self::stopped();
        fixture.start();
        fixture
    }

    fn stopped() -> Self {
        let root = tempfile::Builder::new()
            .prefix("wc-m1-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, daemon: None }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn command(&self) -> Command {
        self.command_with(Path::new(BIN))
    }

    fn command_with(&self, binary: &Path) -> Command {
        let mut cmd = Command::new(binary);
        cmd.current_dir(self.root.path())
            .env_clear()
            .env(ENV, self.root.path());
        cmd
    }

    fn start(&mut self) {
        self.start_with(Path::new(BIN));
    }

    fn start_with(&mut self, binary: &Path) {
        self.start_with_args(binary, &[]);
    }

    fn start_with_args(&mut self, binary: &Path, args: &[&str]) {
        assert!(self.daemon.is_none());
        self.daemon = Some(
            self.command_with(binary)
                .arg("serve")
                .args(args)
                .spawn()
                .unwrap(),
        );
        until(|| {
            assert!(
                self.daemon.as_mut().unwrap().try_wait().unwrap().is_none(),
                "daemon exited during startup"
            );
            UnixStream::connect(self.path("control.sock")).is_ok()
        });
    }

    fn stop(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            daemon.wait().unwrap();
        }
    }

    fn request(&self, action: &str, key: &str) -> Command {
        let mut cmd = self.command();
        cmd.arg(action).arg("--key-file").arg(self.path(key));
        cmd
    }

    fn submit(&self, key: &str, script: &str) -> String {
        let out = self
            .request("submit", key)
            .args(["--", "/bin/sh", "-c", script])
            .output()
            .unwrap();
        successful_text(out).trim().to_owned()
    }

    fn status(&self, key: &str) -> String {
        successful_text(self.request("status", key).output().unwrap())
    }

    fn recent(&self) -> String {
        let output = self
            .command()
            .args(["status", "--recent"])
            .output()
            .unwrap();
        assert!(
            output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        successful_text(output)
    }

    fn wait(&self, key: &str) -> Output {
        self.request("wait", key).output().unwrap()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn queued_caller(&self, caller: &mut Child) -> String {
        let owner = format!("owner=caller:{}", caller.id());
        let mut id = String::new();
        until(|| {
            if caller.try_wait().unwrap().is_some() {
                let mut error = String::new();
                caller
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut error)
                    .unwrap();
                panic!("keyless run exited before joining the queue: {error}");
            }
            let list = successful_text(self.command().arg("status").output().unwrap());
            if let Some(line) = list.lines().find(|line| line.ends_with(&owner)) {
                let (key, status) = line.split_once(' ').unwrap();
                assert!(status.starts_with("queued "));
                id = key.to_owned();
            }
            !id.is_empty()
        });
        id
    }

    fn key(&self, filename: &str) -> String {
        fs::read_to_string(self.path(filename))
            .unwrap()
            .trim()
            .to_owned()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Release any test shell held on its gate, including following a failed assertion.
        let _ = fs::write(self.path("release"), b"");
        self.stop();
    }
}

#[track_caller]
fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for observable process state"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn successful_text(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

const GATE: &str = r#"guard=$(pwd -P); left=240; touch started;
    while [ ! -f release ]; do
        [ -d "$guard" ] && [ "$left" -gt 0 ] || exit 124;
        left=$((left - 1)); sleep 0.05;
    done"#;

fn held_build() -> String {
    format!(
        "printf 'once\n' >> builds; {GATE}; printf 'stdout\\000\\377'; printf 'stderr\\000\\376' >&2; touch finished; exit 7"
    )
}

fn configure_disk_floors(fixture: &Fixture, floors: &[(&Path, u64)]) {
    let floors: Vec<_> = floors
        .iter()
        .map(|(path, min_free_bytes)| serde_json::json!({"path": path, "min_free_bytes": min_free_bytes}))
        .collect();
    let policy = serde_json::json!({"volume_floor": floors});
    fs::write(
        fixture.path("admission-policy"),
        serde_json::to_vec(&policy).unwrap(),
    )
    .unwrap();
}

// Linux has no first-grant memory hold, so the idle wake isolates disk retry.
#[cfg(target_os = "linux")]
#[test]
fn disk_floor_retries_the_fifo_head_without_client_activity_even_while_paused() {
    let mut fixture = Fixture::stopped();
    let volume = fixture.path("volume");
    let available = fixture.path("available-volume");
    fs::create_dir(&available).unwrap();
    configure_disk_floors(&fixture, &[(&available, 1), (&volume, 1)]);
    fixture.start();
    {
        let mut caller = fixture
            .command()
            .args(["run", "--", "/bin/sh", "-c", "touch departed-started"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let abandoned = fixture.queued_caller(&mut caller);
        let status = || {
            successful_text(
                fixture
                    .command()
                    .args(["status", &abandoned])
                    .output()
                    .unwrap(),
            )
        };
        let waiting = status();
        caller.kill().unwrap();
        assert!(!caller.wait().unwrap().success());
        assert!(waiting.contains("admission_wait=unknown"), "{waiting}");
        until(|| status().contains("owner_departed"));
        assert!(!fixture.path("departed-started").exists());
    }
    fixture.submit("disk-a", &held_build());
    fixture.submit(
        "disk-b",
        "test -f finished && touch b-started && printf successor",
    );
    let blocked = fixture.status("disk-a");
    assert!(
        blocked.contains(" queued ") && blocked.contains("admission_wait=unknown"),
        "{blocked}"
    );
    assert!(blocked.contains("floor_bytes=1") && blocked.contains("checked_at_ms="));
    assert!(
        blocked.contains(&format!("path={:?}", volume.to_str().unwrap())),
        "{blocked}"
    );
    assert!(!blocked.contains(" free_bytes=") && !blocked.contains("granted_ms="));
    assert_eq!(fixture.status("disk-a"), blocked);
    assert!(!fixture.status("disk-b").contains("admission_wait="));
    assert!(
        successful_text(
            fixture
                .command()
                .args(["service", "pause"])
                .output()
                .unwrap()
        )
        .contains("admission=paused")
    );

    assert_eq!(
        fixture.status("disk-a"),
        blocked,
        "pause bypassed the disk floor"
    );
    assert!(!fixture.path("started").exists());

    fs::create_dir(volume).unwrap();
    // Read fixture files only. Status/wait clients would mask a missing timer.
    let deadline = Instant::now() + Duration::from_secs(38);
    while !fixture.path("started").exists() {
        assert!(
            Instant::now() < deadline,
            "disk-blocked head did not wake without a client"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!fixture.path("b-started").exists());
    assert!(!fixture.status("disk-a").contains("admission_wait="));
    fs::write(fixture.path("release"), []).unwrap();
    assert_eq!(fixture.wait("disk-a").status.code(), Some(7));
    assert_eq!(successful_text(fixture.wait("disk-b")), "successor");
}

#[test]
fn disk_floor_is_opt_in_and_reports_below_floor_without_granting() {
    let mut fixture = Fixture::new();
    fixture.submit("default", "printf ordinary");
    assert_eq!(successful_text(fixture.wait("default")), "ordinary");
    assert!(!fixture.status("default").contains("admission_wait="));
    fixture.stop();

    let volume = fixture.path("volume");
    fs::create_dir(&volume).unwrap();
    let output = successful_text(Command::new("df").arg("-Pk").arg(&volume).output().unwrap());
    let total_kib: u64 = output
        .lines()
        .nth(1)
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let floor = total_kib.checked_mul(1024).unwrap().checked_add(1).unwrap();
    configure_disk_floors(&fixture, &[(&volume, floor)]);
    fixture.start();
    fixture.submit("below", "touch ran-below-floor");
    let status = fixture.status("below");
    assert!(
        status.contains(" queued ") && status.contains("admission_wait=below_floor"),
        "{status}"
    );
    assert!(status.contains(&format!("floor_bytes={floor}")));
    let free: u64 = status
        .split_whitespace()
        .find_map(|part| part.strip_prefix("free_bytes="))
        .unwrap()
        .parse()
        .unwrap();
    assert!(free < floor && !status.contains("granted_ms="));
    assert!(
        successful_text(fixture.request("cancel", "below").output().unwrap()).contains("cancelled")
    );
    assert!(!fixture.path("ran-below-floor").exists());
}

#[test]
fn losing_the_configured_volume_does_not_interrupt_an_existing_holder() {
    let mut fixture = Fixture::stopped();
    let volume = fixture.path("volume");
    fs::create_dir(&volume).unwrap();
    configure_disk_floors(&fixture, &[(&volume, 1)]);
    fixture.start();
    fixture.submit("active", &held_build());
    until(|| fixture.path("started").exists());
    fs::remove_dir(volume).unwrap();
    fixture.submit("next", "touch ran-next");
    assert!(fixture.status("active").contains("running pid="));
    assert!(!fixture.status("next").contains("admission_wait="));

    fs::write(fixture.path("release"), []).unwrap();
    let result = fixture.wait("active");
    assert_eq!(result.status.code(), Some(7));
    assert_eq!(result.stdout, b"stdout\0\xff");
    assert_eq!(result.stderr, b"stderr\0\xfe");
    let blocked = fixture.status("next");
    assert!(blocked.contains("admission_wait=unknown") && !blocked.contains("granted_ms="));
    assert!(
        successful_text(fixture.request("cancel", "next").output().unwrap()).contains("cancelled")
    );
    assert!(!fixture.path("ran-next").exists());
}

#[test]
fn cli_reports_the_chill_name() {
    let fixture = Fixture::stopped();
    let help = successful_text(fixture.command().arg("--help").output().unwrap());
    assert!(help.starts_with("chill serve\n"));
    assert!(help.contains("chill submit|run"));
    assert!(help.contains(ENV));

    let offline = fixture.command().arg("status").output().unwrap();
    assert_eq!(offline.status.code(), Some(125));
    assert!(offline.stderr.starts_with(b"chill: "));
}

#[test]
fn queue_selection_requires_an_explicit_unambiguous_directory() {
    let fixture = Fixture::new();
    let other = Fixture::stopped();
    let legacy = "WORKSTATION_COORDINATOR_STATE_DIR";
    let missing = fixture
        .command()
        .env_remove(ENV)
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Set CHILL_STATE_DIR"));

    let conflict = fixture
        .command()
        .env(legacy, other.root.path())
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("must name the same queue"));

    successful_text(
        fixture
            .command()
            .env(legacy, ".")
            .arg("status")
            .output()
            .unwrap(),
    );
}

#[test]
fn current_setting_rejoins_job_submitted_with_legacy_setting() {
    let fixture = Fixture::new();
    let legacy = "WORKSTATION_COORDINATOR_STATE_DIR";
    let id = successful_text(
        fixture
            .request("submit", "legacy.key")
            .env_remove(ENV)
            .env(legacy, fixture.root.path())
            .args(["--", "/bin/sh", "-c", "printf 'retained output'; exit 7"])
            .output()
            .unwrap(),
    );

    assert_eq!(id.trim(), fixture.key("legacy.key"));
    assert!(fixture.status("legacy.key").contains(id.trim()));
    let replay = fixture.wait("legacy.key");
    assert_eq!(replay.status.code(), Some(7));
    assert_eq!(replay.stdout, b"retained output");
    assert!(replay.stderr.is_empty());
}

#[test]
fn version_is_available_without_a_state_directory() {
    let home = tempfile::tempdir().unwrap();
    let expected = format!("{} {}\n", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let output = Command::new(BIN)
            .arg(flag)
            .env_clear()
            .env("HOME", home.path())
            .current_dir(home.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{flag} returned {}", output.status);
        assert_eq!(output.stdout.as_slice(), expected.as_bytes());
        assert!(output.stderr.is_empty());
        assert!(fs::read_dir(home.path()).unwrap().next().is_none());
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn keyless_run_withdraws_only_if_its_caller_departs_before_grant() {
    let mut fixture = Fixture::new();
    fixture.submit("blocker", GATE);
    until(|| fixture.path("started").exists());

    let run = |script: &str| {
        fixture
            .command()
            .args(["run", "--", "/bin/sh", "-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let status =
        |id: &str| successful_text(fixture.command().args(["status", id]).output().unwrap());

    let mut departed = run("touch should-not-start");
    let departed_id = fixture.queued_caller(&mut departed);
    departed.kill().unwrap();
    departed.wait().unwrap();

    let live_gate = GATE
        .replace("release", "release-live")
        .replace("started", "started-live");
    let mut live = run(&format!(
        "{live_gate}; printf 'live-out'; printf 'live-err' >&2; exit 7"
    ));
    let live_id = fixture.queued_caller(&mut live);
    // Observe over an independent wait socket, then disconnect while the owner lives.
    let mut watcher = UnixStream::connect(fixture.path("control.sock")).unwrap();
    watcher
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    writeln!(
        watcher,
        r#"{{"Observe":{{"id":"{live_id}","output":true}}}}"#
    )
    .unwrap();
    let mut reply = String::new();
    BufReader::new(watcher).read_line(&mut reply).unwrap();
    assert!(reply.contains(r#""status":"Queued""#), "{reply}");

    fs::write(fixture.path("release"), "").unwrap();
    until(|| fixture.path("started-live").exists());
    let withdrawal = status(&departed_id);
    assert!(withdrawal.contains("owner_departed"));
    assert!(withdrawal.contains("finished_ms="));
    assert!(!withdrawal.contains("granted_ms="));
    assert!(!fixture.path("should-not-start").exists());
    assert!(status(&live_id).contains("granted_ms="));

    live.kill().unwrap();
    live.wait().unwrap();
    let running = status(&live_id);
    assert!(running.contains("running pid="));
    assert!(running.contains(&format!(
        "owner=caller:{} caller_scope=provenance",
        live.id()
    )));
    fs::write(fixture.path("release-live"), "").unwrap();
    let output = fixture.command().args(["wait", &live_id]).output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"live-out");
    assert_eq!(output.stderr, b"live-err");
    let output = run("printf 'out'; printf 'err' >&2")
        .wait_with_output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"out");
    assert_eq!(output.stderr, b"err");

    fixture.stop();
    fixture.start();
    let recovered = successful_text(
        fixture
            .command()
            .args(["status", &departed_id])
            .output()
            .unwrap(),
    );
    assert_eq!(recovered, withdrawal);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn caller_withdrawal_and_attempt_rejoin_share_one_grant_slot() {
    let mut fixture = Fixture::new();
    let seed = GATE
        .replace("release", "release-seed")
        .replace("started", "started-seed");
    fixture.submit("seed", &seed);
    until(|| fixture.path("started-seed").exists());

    let mut shell = fixture
        .command()
        .args(["run", "--", "/bin/sh", "-c", "touch departed-started"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let departed = fixture.queued_caller(&mut shell);
    let original = held_build();
    let a = fixture.submit("original", &original);
    assert!(fixture.status("original").contains(" queued "));
    shell.kill().unwrap();
    assert!(!shell.wait().unwrap().success());

    fs::write(fixture.path("release-seed"), []).unwrap();
    until(|| fixture.path("started").exists());
    let status = |fixture: &Fixture, id: &str| {
        successful_text(fixture.command().args(["status", id]).output().unwrap())
    };
    let withdrawal = status(&fixture, &departed);
    assert!(withdrawal.contains("owner_departed"));
    assert!(withdrawal.contains("finished_ms="));
    assert!(!withdrawal.contains("granted_ms="));
    let record = fixture.path(&format!("{a}.json"));
    assert!(fixture.status("original").contains("running pid="));
    let grant = fs::read(&record).unwrap();

    fixture.stop();
    fixture.start();
    assert_eq!(status(&fixture, &departed), withdrawal);
    assert!(fixture.status("original").contains("running pid="));
    assert_eq!(fixture.submit("original", &original), a);
    assert_eq!(fs::read(&record).unwrap(), grant);
    let active = successful_text(fixture.command().arg("status").output().unwrap());
    assert!(active.starts_with(&format!("{a} running pid=")));

    let waiter = fixture
        .request("wait", "original")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let successor = "test -f finished && printf 'once\n' >> successor.starts && printf successor";
    let b = fixture.submit("successor", successor);
    assert!(fixture.status("successor").contains(" queued "));
    assert!(!fixture.path("successor.starts").exists());
    fs::write(fixture.path("release"), []).unwrap();

    let output = waiter.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"stdout\0\xff");
    assert_eq!(output.stderr, b"stderr\0\xfe");
    assert_eq!(successful_text(fixture.wait("successor")), "successor");
    assert_eq!(fixture.submit("successor", successor), b);
    assert_eq!(
        fs::read(fixture.path("successor.starts")).unwrap(),
        b"once\n"
    );
    assert_eq!(fs::read(fixture.path("builds")).unwrap(), b"once\n");
    assert!(!fixture.path("departed-started").exists());
}

#[test]
fn durable_owner_labels_are_optional_and_stable_on_replay() {
    let mut fixture = Fixture::new();
    let submit = |label: Option<&str>| {
        let mut command = fixture.request("submit", "named");
        if let Some(label) = label {
            command.args(["--owner", label]);
        }
        command.args(["--", "/usr/bin/true"]).output().unwrap()
    };
    let id = successful_text(submit(Some("agent:review")));
    assert!(fixture.wait("named").status.success());
    assert_eq!(successful_text(submit(Some("agent:review"))), id);
    assert_eq!(successful_text(submit(None)), id);
    let conflict = submit(Some("agent:other"));
    assert_eq!(conflict.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("different owner label"));
    assert!(fixture.status("named").contains("owner=\"agent:review\""));

    let legacy = fixture.submit("legacy", "/usr/bin/true");
    assert!(fixture.wait("legacy").status.success());
    assert!(
        !fs::read_to_string(fixture.path(&format!("{legacy}.json")))
            .unwrap()
            .contains("\"owner\"")
    );
    fixture.stop();
    fixture.start();
    assert!(
        fixture
            .status("legacy")
            .contains(&format!("owner=key:{legacy}"))
    );
    assert_eq!(fixture.submit("legacy", "/usr/bin/true"), legacy);
    assert!(fixture.status("named").contains("owner=\"agent:review\""));
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_rejects_challenge_reply_written_by_a_different_process() {
    use std::os::fd::OwnedFd;

    let fixture = Fixture::new();
    let mut stream = UnixStream::connect(fixture.path("control.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let id = "1".repeat(32);
    let request = serde_json::json!({"Run": {"id": id, "invocation": {
        "cwd": fixture.root.path().as_os_str().as_bytes(),
        "argv": [b"/usr/bin/true"],
        "env": [],
    }}});
    writeln!(stream, "{request}").unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut reply = String::new();
    reader.read_line(&mut reply).unwrap();
    let challenge: serde_json::Value = serde_json::from_str(&reply).unwrap();
    let socket = OwnedFd::from(stream);
    let mut different_peer = Command::new("/bin/sh")
        .args([
            "-c",
            "printf '\"%s\"\n' \"$1\"; read -r stop",
            "reply",
            challenge["ConfirmCaller"].as_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(socket))
        .spawn()
        .unwrap();
    reply.clear();
    let read = reader.read_line(&mut reply);
    different_peer.kill().unwrap();
    different_peer.wait().unwrap();
    read.unwrap();
    assert!(reply.contains("identity changed"), "{reply}");
    assert!(!fixture.path(&format!("{id}.json")).exists());
}

#[test]
fn caller_loss_preserves_queue_exact_output_audit_and_exit() {
    let fixture = Fixture::new();
    let script = held_build();
    let mut caller = fixture
        .request("run", "first-key")
        .args(["--", "/bin/sh", "-c", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until(|| fixture.path("started").exists());
    caller.kill().unwrap();
    assert!(!caller.wait().unwrap().success());

    let first = fixture.key("first-key");
    assert!(fixture.status("first-key").contains("running pid="));
    assert_eq!(fixture.submit("first-key", &script), first);
    let second = fixture.submit("second-key", "test -f finished && printf second");
    assert_ne!(first, second);
    let queued = fixture.status("second-key");
    assert!(queued.contains("queued reason=slot-occupied"), "{queued}");
    assert!(!queued.contains("started_ms="));

    fs::write(fixture.path("release"), b"").unwrap();
    let result = fixture.wait("first-key");
    assert_eq!(result.status.code(), Some(7));
    assert_eq!(result.stdout, b"stdout\0\xff");
    assert_eq!(result.stderr, b"stderr\0\xfe");
    assert_eq!(successful_text(fixture.wait("second-key")), "second");
    assert_eq!(fs::read(fixture.path("builds")).unwrap(), b"once\n");

    let finished = fixture.status("second-key");
    assert!(
        finished.contains("exited code=0 reason=slot-occupied"),
        "{finished}"
    );
    let times: Vec<u64> = [
        "submitted_ms=",
        "granted_ms=",
        "started_ms=",
        "finished_ms=",
    ]
    .map(|label| {
        finished
            .split_whitespace()
            .find_map(|part| part.strip_prefix(label))
            .unwrap()
            .parse()
            .unwrap()
    })
    .into();
    assert!(
        times.windows(2).all(|pair| pair[0] <= pair[1]),
        "{finished}"
    );
}

#[test]
fn contended_preview_preserves_fifo_and_replay_evidence() {
    let fixture = Fixture::new();
    fixture.submit("holder", GATE);
    until(|| fixture.path("started").exists());
    let holder = fixture.status("holder");
    assert!(holder.contains("preview=not-applicable"), "{holder}");
    assert!(holder.contains("reason=slot-available"), "{holder}");

    let head_gate = GATE
        .replace("release", "release-head")
        .replace("started", "head-started");
    let head_command = format!("printf 'head\n' >> order; {head_gate}; printf head");
    let head = fixture.submit("head", &head_command);
    fixture.submit("tail", "printf 'tail\n' >> order; printf tail");

    let record_path = fixture.path(&format!("{head}.json"));
    let queued_bytes = fs::read(&record_path).unwrap();
    let queued: serde_json::Value = serde_json::from_slice(&queued_bytes).unwrap();
    let preview = &queued["audit"]["admission_preview"];
    assert!(
        preview.is_object(),
        "retained contended preview missing: {queued}"
    );
    assert_eq!(queued["audit"]["slot_occupied"], true);
    assert!(queued["audit"]["granted_ms"].is_null(), "{queued}");
    assert!(matches!(
        preview["pressure"].as_str(),
        Some("normal" | "warning" | "critical" | "unavailable")
    ));
    assert!(matches!(
        preview["verdict"].as_str(),
        Some("defer" | "insufficient_evidence")
    ));
    assert_eq!(preview["workload_memory"], "unknown");
    assert!(preview["paging"]["state"].is_string(), "{preview}");
    for key in ["head", "tail"] {
        let status = fixture.status(key);
        assert!(status.contains("queued reason=slot-occupied"), "{status}");
        assert!(!status.contains("granted_ms="), "{status}");
    }
    let head_status = fixture.status("head");
    assert!(head_status.contains("preview="), "{head_status}");
    assert!(
        head_status.contains("reason=slot-occupied"),
        "{head_status}"
    );
    assert_eq!(fixture.submit("head", &head_command), head);
    assert_eq!(fs::read(&record_path).unwrap(), queued_bytes);
    assert!(!fixture.path("order").exists());

    fs::write(fixture.path("release"), b"").unwrap();
    assert!(fixture.wait("holder").status.success());
    until(|| fixture.path("head-started").exists());
    assert_eq!(fs::read(fixture.path("order")).unwrap(), b"head\n");
    let tail = fixture.status("tail");
    assert!(tail.contains("queued reason=slot-occupied"), "{tail}");
    assert!(!tail.contains("granted_ms="), "{tail}");

    fs::write(fixture.path("release-head"), b"").unwrap();
    assert_eq!(successful_text(fixture.wait("head")), "head");
    assert_eq!(successful_text(fixture.wait("tail")), "tail");
    assert!(successful_text(fixture.command().arg("status").output().unwrap()).is_empty());
    let settled = fs::read(&record_path).unwrap();
    let settled_record: serde_json::Value = serde_json::from_slice(&settled).unwrap();
    assert_eq!(&settled_record["audit"]["admission_preview"], preview);
    assert_eq!(fixture.submit("head", &head_command), head);
    assert_eq!(successful_text(fixture.wait("head")), "head");
    assert!(successful_text(fixture.command().arg("status").output().unwrap()).is_empty());
    assert_eq!(fs::read(&record_path).unwrap(), settled);
    assert_eq!(fs::read(fixture.path("order")).unwrap(), b"head\ntail\n");
}

#[test]
fn queued_cancellation_survives_retry_restart_and_history_pruning_without_launch() {
    let mut fixture = Fixture::new();
    fixture.submit("active-key", &held_build());
    until(|| fixture.path("started").exists());

    let script = "printf unwanted >> cancelled-build";
    let mut caller = fixture
        .request("run", "cancelled-key")
        .args(["--", "/bin/sh", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until(|| {
        assert!(
            caller.try_wait().unwrap().is_none(),
            "run exited before cancellation"
        );
        let observation = fixture.request("status", "cancelled-key").output().unwrap();
        observation.status.success()
            && String::from_utf8_lossy(&observation.stdout).contains(" queued ")
    });
    let id = fixture.key("cancelled-key");
    fixture.submit("next-key", "test -f finished && printf next");
    assert!(caller.try_wait().unwrap().is_none());
    let cancelled = successful_text(fixture.request("cancel", "cancelled-key").output().unwrap());
    assert_eq!(cancelled.trim(), format!("{id} cancelled"));
    until(|| caller.try_wait().unwrap().is_some());
    let cancelled_caller = caller.wait_with_output().unwrap();
    assert_eq!(cancelled_caller.status.code(), Some(125));
    assert!(cancelled_caller.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&cancelled_caller.stderr).contains(&format!("job {id}: cancelled"))
    );
    assert!(!fixture.path("cancelled-build").exists());
    let audit = fixture.status("cancelled-key");
    assert!(audit.contains("cancelled reason=slot-occupied"));
    assert!(audit.contains("finished_ms="));
    assert!(!audit.contains("granted_ms=") && !audit.contains("started_ms="));
    assert_eq!(
        successful_text(fixture.command().args(["cancel", &id]).output().unwrap()),
        cancelled
    );
    assert_eq!(fixture.status("cancelled-key"), audit);
    assert_eq!(fixture.submit("cancelled-key", script), id);
    assert!(fixture.status("active-key").contains("running pid="));
    assert!(fixture.status("next-key").contains(" queued "));

    fs::write(fixture.path("release"), b"").unwrap();
    let held = fixture.wait("active-key");
    assert_eq!(held.status.code(), Some(7));
    assert_eq!(held.stdout, b"stdout\0\xff");
    assert_eq!(successful_text(fixture.wait("next-key")), "next");
    assert!(!fixture.path("cancelled-build").exists());
    let late = fixture.request("cancel", "active-key").output().unwrap();
    assert_eq!(late.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&late.stderr).contains("job already finished"));

    fixture.stop();
    fixture.start();
    assert_eq!(fixture.status("cancelled-key"), audit);
    for index in 0..14 {
        let key = format!("retention-{index}");
        fixture.submit(&key, "true");
        successful_text(fixture.wait(&key));
    }
    fixture.stop();
    fixture.start();
    assert_eq!(
        fixture.status("cancelled-key"),
        format!("{id} cancelled owner=key:{id}\n")
    );
    assert_eq!(
        successful_text(fixture.request("cancel", "cancelled-key").output().unwrap()),
        cancelled
    );
    assert_eq!(fixture.submit("cancelled-key", script), id);
    let ended = fixture.wait("cancelled-key");
    assert_eq!(ended.status.code(), Some(125));
    assert!(ended.stdout.is_empty());
    assert!(String::from_utf8_lossy(&ended.stderr).contains("cancelled"));
    let conflict = fixture
        .request("submit", "cancelled-key")
        .args(["--", "/bin/sh", "-c", "touch cancellation-conflict"])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("key conflict"));
    assert!(!fixture.path("cancelled-build").exists());
    assert!(!fixture.path("cancellation-conflict").exists());
    assert!(!fixture.path(&format!("{id}.out")).exists());
    assert!(!fixture.path(&format!("{id}.err")).exists());
}

#[test]
fn concurrent_key_creation_is_atomic_and_conflicting_payloads_do_not_run() {
    let fixture = Fixture::new();
    let script = "printf 'once\n' >> builds";
    let mut first = fixture.request("submit", "same-key");
    let mut second = fixture.request("submit", "same-key");
    for cmd in [&mut first, &mut second] {
        cmd.args(["--", "/bin/sh", "-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    let first = first.spawn().unwrap();
    let second = second.spawn().unwrap();
    let id = successful_text(first.wait_with_output().unwrap());
    assert_eq!(successful_text(second.wait_with_output().unwrap()), id);
    assert_eq!(fixture.key("same-key"), id.trim());
    assert!(fixture.wait("same-key").status.success());

    let conflict = fixture
        .request("submit", "same-key")
        .args(["--", "/bin/sh", "-c", "printf conflict >> builds"])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("key conflict"));
    let conflict = fixture
        .request("submit", "same-key")
        .current_dir("/")
        .args(["--", "/bin/sh", "-c", script])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("key conflict"));

    let next = fixture.submit("fresh-key", script);
    assert_ne!(next, id.trim());
    assert!(fixture.wait("fresh-key").status.success());
    assert_eq!(fs::read(fixture.path("builds")).unwrap(), b"once\nonce\n");
}

#[test]
fn caller_cwd_path_environment_arguments_and_empty_stdin_are_preserved() {
    let fixture = Fixture::new();
    let work = fixture.path("caller working dir");
    fs::create_dir(&work).unwrap();
    let executable = work.join("local-probe");
    fs::write(&executable, b"#!/bin/sh\n        if read -r ignored; then exit 12; fi\n        [ -z \"$2\" ] || exit 13\n        printf '%s\\000%s' \"$1\" \"$WC_PRIVATE_ENV\"\n        pwd -P >&2\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let out = fixture
        .request("run", "context-key")
        .current_dir(&work)
        .env("PATH", ".:/usr/bin:/bin")
        .env(
            "WC_PRIVATE_ENV",
            OsString::from_vec(b"secret-env-phrase\xfe".to_vec()),
        )
        .args([
            OsString::from("--"),
            OsString::from("local-probe"),
            OsString::from_vec(b"secret-argv-phrase\xff".to_vec()),
            OsString::new(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"secret-argv-phrase\xff\0secret-env-phrase\xfe");
    assert_eq!(
        String::from_utf8(out.stderr).unwrap().trim(),
        work.canonicalize().unwrap().to_str().unwrap()
    );

    let record = fixture.path(&format!("{}.json", fixture.key("context-key")));
    let metadata = fs::metadata(&record).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let stored = fs::read_to_string(record).unwrap();
    for secret in [
        "secret-argv-phrase",
        "secret-env-phrase",
        "WC_PRIVATE_ENV",
        "caller working dir",
        "local-probe",
    ] {
        assert!(!stored.contains(secret), "{stored}");
    }
}

#[test]
fn scheduler_restart_rejoins_owner_and_replays_noisy_output_and_term() {
    let mut fixture = Fixture::new();
    let script = r#"
import os, pathlib, resource, signal, subprocess, sys, time
assert os.getpgrp() == os.getpid()
if sys.platform == 'darwin':
    subprocess.run([sys.executable, '-c', '''
import pathlib, resource
memory = bytearray(32 * 1024 * 1024)
memory[::4096] = bytes([1]) * (len(memory) // 4096)
pathlib.Path("descendant-peak").write_text(str(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss))
'''], check=True)
pathlib.Path('owner').write_text(str(os.getsid(0)))
with open('launches', 'a') as file: file.write('A\n')
signal.signal(signal.SIGTERM, lambda *_: open('terms', 'ab').write(b'T'))
pathlib.Path('started').touch()
deadline = time.monotonic() + 12
while not pathlib.Path('release').exists():
    if time.monotonic() >= deadline: raise SystemExit(96)
    time.sleep(.01)
for fd, byte in [(1, b'O'), (2, b'E')]:
    for _ in range(65):
        data = memoryview(byte * 65536)
        while data: data = data[os.write(fd, data):]
pathlib.Path('effect').write_text('finished')
if sys.platform == 'darwin':
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    pathlib.Path('leader-peak').write_text(str(peak))
raise SystemExit(41)
"#;
    let rival = fixture.command().arg("serve").output().unwrap();
    assert!(String::from_utf8_lossy(&rival.stderr).contains("already owns"));
    let submit = |fixture: &Fixture| {
        fixture
            .request("submit", "orphan-key")
            .args(["--", "python3", "-c", script])
            .env("PATH", std::env::var_os("PATH").unwrap())
            .output()
            .unwrap()
    };
    let id = successful_text(submit(&fixture)).trim().to_owned();
    until(|| fixture.path("started").exists());
    fixture.submit("queued-key", "touch should-not-start");
    assert!(fixture.status("queued-key").contains("queued"));
    let mut cancel = UnixStream::connect(fixture.path("control.sock")).unwrap();
    writeln!(cancel, r#"{{"Cancel":{{"id":"{id}"}}}}"#).unwrap();
    until(|| fs::read(fixture.path("terms")).is_ok_and(|data| data == b"T"));

    fixture.stop();
    drop(cancel); // The caller never observed the first cancellation reply.
    fixture.start();
    assert!(fixture.status("queued-key").contains("abandoned"));
    assert!(fixture.status("orphan-key").contains("cancelling"));
    assert_eq!(successful_text(submit(&fixture)).trim(), id);
    let retry = fixture.request("cancel", "orphan-key").output().unwrap();
    assert!(successful_text(retry).contains("cancel_requested=term signalled"));
    fixture.submit("next", "test -f effect && printf next");
    assert!(fixture.status("next").contains("queued"));

    fixture.stop();
    fs::write(fixture.path("release"), []).unwrap();
    let receipt = fixture.path(&format!("{id}/receipt"));
    until(|| receipt.exists());
    let receipt_before = fs::read(&receipt).unwrap();
    assert_eq!(fs::read(fixture.path("effect")).unwrap(), b"finished");
    fixture.start();
    let result = fixture.wait("orphan-key");
    assert_eq!(result.status.code(), Some(41));
    let cap = 4 * 1024 * 1024;
    assert_eq!(result.stdout, vec![b'O'; cap]);
    assert_eq!(&result.stderr[..cap], vec![b'E'; cap]);
    assert!(String::from_utf8_lossy(&result.stderr[cap..]).contains("output exceeded"));
    let status = fixture.status("orphan-key");
    assert!(status.contains("cancel_requested=term signalled"));
    let record_path = fixture.path(&format!("{id}.json"));
    let record_before = fs::read(&record_path).unwrap();
    let receipt_json: serde_json::Value = serde_json::from_slice(&receipt_before).unwrap();
    let record_json: serde_json::Value = serde_json::from_slice(&record_before).unwrap();
    let observed = &receipt_json[1]["Exited"]["observed_memory"];
    assert_eq!(&record_json["audit"]["observed_memory"], observed);
    #[cfg(target_os = "macos")]
    {
        assert_eq!(observed["kind"], "darwin_wait4_leader_max_rss");
        let bytes = observed["bytes"].as_u64().unwrap();
        let peak = |name| -> u64 {
            fs::read_to_string(fixture.path(name))
                .unwrap()
                .parse()
                .unwrap()
        };
        let leader = peak("leader-peak");
        let descendant = peak("descendant-peak");
        assert!(descendant >= 32 * 1024 * 1024 && descendant > leader);
        assert!(
            bytes >= descendant,
            "waited child peak missing: {bytes} < {descendant}"
        );
        assert!(status.contains(&format!("observed memory: Darwin wait4 peak RSS {bytes} B")));
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(observed.is_null());
        assert!(status.contains("observed memory: unavailable"));
    }
    assert!(status.contains("workload_memory=unknown"));
    let by_id = fixture.command().args(["status", &id]).output().unwrap();
    assert_eq!(successful_text(by_id), status);
    assert_eq!(successful_text(submit(&fixture)).trim(), id);
    assert_eq!(fixture.status("orphan-key"), status);
    assert_eq!(fs::read(&record_path).unwrap(), record_before);
    assert_eq!(fs::read(&receipt).unwrap(), receipt_before);
    assert_eq!(fs::read(fixture.path("terms")).unwrap(), b"T");
    assert_eq!(fs::read(fixture.path("launches")).unwrap(), b"A\n");
    assert!(!fixture.path("should-not-start").exists());
}

struct PausedOwner(libc::pid_t);

impl PausedOwner {
    fn stop(pid: libc::pid_t) -> Self {
        // SAFETY: the fixture reported its actual owner session leader.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        Self(pid)
    }
}

impl Drop for PausedOwner {
    fn drop(&mut self) {
        // SAFETY: the stopped fixture remains live with its PID pinned.
        let _ = unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

#[test]
fn unsupervisable_owner_offer_is_withdrawn_and_late_receipt_preserves_release() {
    let mut fixture = Fixture::new();
    let script = r#"
import os, pathlib, time
pathlib.Path('owner').write_text(str(os.getsid(0)))
deadline = time.monotonic() + 15
while not pathlib.Path('a-stop').exists():
    if time.monotonic() >= deadline: raise SystemExit(96)
    time.sleep(.01)
print('late-A')
raise SystemExit(23)
"#;
    let submitted = fixture
        .request("submit", "job-a")
        .args(["--", "python3", "-c", script])
        .env("PATH", std::env::var_os("PATH").unwrap())
        .output()
        .unwrap();
    let a = successful_text(submitted).trim().to_owned();
    until(|| fixture.path("owner").exists() && fixture.status("job-a").contains("running"));
    let pid = fs::read_to_string(fixture.path("owner"))
        .unwrap()
        .parse()
        .unwrap();
    let release = |fixture: &Fixture, offer: &str| {
        fixture
            .command()
            .args(["release", &a, offer])
            .output()
            .unwrap()
    };
    let offer = |fixture: &Fixture| {
        until(|| {
            fixture
                .status("job-a")
                .contains("cannot_verify (slot blocked)")
        });
        fixture
            .status("job-a")
            .split_whitespace()
            .last()
            .unwrap()
            .to_owned()
    };

    let suspended = PausedOwner::stop(pid);
    let retired = offer(&fixture);
    drop(suspended);
    until(|| fixture.status("job-a").contains("running"));
    assert_eq!(release(&fixture, &retired).status.code(), Some(1));

    let suspended = PausedOwner::stop(pid);
    let old = offer(&fixture);
    fixture.stop();
    fixture.start();
    let fresh = offer(&fixture);
    assert_ne!(old, fresh);
    assert_eq!(release(&fixture, &old).status.code(), Some(1));
    let recent = fixture.recent();
    assert!(recent.starts_with(&format!("{a} cannot_verify (slot held)")));
    assert!(!recent.contains("finished_ms=") && !recent.contains(&fresh));

    // Publish a receipt for the same ID with a different full nonce. It must
    // neither settle A nor bypass the explicit release while A is stopped.
    let receipt = fixture.path(&format!("{a}/receipt"));
    let a_record = fixture.path(&format!("{a}.json"));
    let before: serde_json::Value = serde_json::from_slice(&fs::read(&a_record).unwrap()).unwrap();
    let mut wrong_nonce = before["nonce"].clone();
    wrong_nonce[15] = (wrong_nonce[15].as_u64().unwrap() ^ 1).into();
    fs::write(
        &receipt,
        serde_json::to_vec(&serde_json::json!([
            {"id": a, "nonce": wrong_nonce}, "NotLaunched"
        ]))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(offer(&fixture), fresh);
    assert!(successful_text(release(&fixture, &fresh)).contains("origin=operator"));
    let attestation: serde_json::Value =
        serde_json::from_slice(&fs::read(&a_record).unwrap()).unwrap();
    assert_eq!(attestation["phase"], "Granted");
    assert!(fixture.recent().is_empty());
    let known_id = fixture.status("job-a");
    assert!(known_id.starts_with(&format!("{a} launch-unknown ")));
    assert!(known_id.contains("slot-released origin=operator"));

    let b = fixture.submit("job-b", &held_build());
    until(|| fixture.status("job-b").contains("running"));
    let b_record = fixture.path(&format!("{b}.json"));
    let b_before = fs::read(&b_record).unwrap();
    fs::write(fixture.path("a-stop"), []).unwrap();
    drop(suspended);
    until(|| fixture.status("job-a").contains("exited code=23"));
    let late = fixture.wait("job-a");
    assert_eq!(late.status.code(), Some(23));
    assert_eq!(late.stdout, b"late-A\n");
    let recent = fixture.recent();
    assert!(recent.contains(&format!("{a} exited code=23 (slot released)")));
    assert!(!recent.contains(&fresh) && !recent.contains("late-A"));
    let adopted: serde_json::Value = serde_json::from_slice(&fs::read(a_record).unwrap()).unwrap();
    assert_eq!(adopted["release"], attestation["release"]);
    assert_eq!(adopted["nonce"], attestation["nonce"]);
    assert_eq!(fs::read(b_record).unwrap(), b_before);
    assert!(fixture.status("job-b").contains("running"));
    fs::write(fixture.path("release"), []).unwrap();
    assert_eq!(fixture.wait("job-b").status.code(), Some(7));
}

#[test]
fn pruning_keeps_spent_identities_and_truncation_is_visible() {
    let mut fixture = Fixture::new();
    let script = "printf once >> builds; dd if=/dev/zero bs=1024 count=4100 2>/dev/null; printf tail >&2; exit 9";
    let id = fixture.submit("large-key", script);
    let truncated = fixture.wait("large-key");
    assert_eq!(truncated.status.code(), Some(9));
    assert_eq!(truncated.stdout.len(), 4 * 1024 * 1024);
    assert!(truncated.stderr.starts_with(b"tail"));
    assert!(String::from_utf8_lossy(&truncated.stderr).contains("output exceeded"));
    let initial_status = fixture.status("large-key");
    assert!(initial_status.contains("output-truncated"));
    #[cfg(target_os = "macos")]
    assert!(initial_status.contains("observed memory: Darwin wait4 peak RSS"));
    let receipt_path = fixture.path(&format!("{id}/receipt"));
    let receipt_before = fs::read(&receipt_path).unwrap();

    let mut disconnected = UnixStream::connect(fixture.path("control.sock")).unwrap();
    writeln!(
        disconnected,
        r#"{{"Observe":{{"id":"{id}","output":true}}}}"#
    )
    .unwrap();
    disconnected.read_exact(&mut [0]).unwrap();
    drop(disconnected);
    assert!(fixture.status("large-key").contains("exited code=9"));

    let mut retained = Vec::new();
    for index in 0..16 {
        let next = format!("retention-{index}");
        retained.push(fixture.submit(&next, "true"));
        assert!(fixture.wait(&next).status.success());
    }
    let status = fixture.status("large-key");
    assert!(status.contains("exited code=9 output-expired"));
    assert!(status.contains("observed memory: unavailable"));
    assert!(!status.contains("submitted_ms="));
    assert_eq!(fs::read(&receipt_path).unwrap(), receipt_before);
    assert!(
        fs::metadata(fixture.path(&format!("{id}.json")))
            .unwrap()
            .len()
            < 250
    );
    let recent = fixture.recent();
    let newest: Vec<_> = recent
        .lines()
        .map(|line| line.split_once(' ').unwrap().0)
        .collect();
    assert_eq!(newest, retained.iter().rev().collect::<Vec<_>>());
    fixture.stop();
    fixture.start();
    assert_eq!(fixture.recent(), recent);
    assert_eq!(fixture.status("large-key"), status);
    assert_eq!(fixture.submit("large-key", script), id);
    let expired = fixture.wait("large-key");
    assert_eq!(expired.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&expired.stderr).contains("exited code=9 output-expired"));
    assert_eq!(fs::read(fixture.path("builds")).unwrap(), b"once");
}

#[test]
fn recent_workload_history_matches_original_receipts_without_changing_fifo() {
    let work = format!(
        r#"case "$(/bin/cat workload-mode)" in
        complete) exit 0 ;;
        failed) dd if=/dev/zero bs=1024 count=4100 2>/dev/null; exit 9 ;;
        signal) kill -TERM "$$"; exit 97 ;;
        hold) printf 'match\n' >> workload-order; {GATE} ;;
        *) exit 98 ;;
        esac"#,
    );
    for with_history in [false, true] {
        let fixture = Fixture::new();
        let mut original = Vec::new();
        if with_history {
            for (mode, code) in [("complete", 0), ("failed", 9), ("signal", 143)] {
                fs::write(fixture.path("workload-mode"), mode).unwrap();
                let id = fixture.submit(mode, &work);
                let result = fixture.wait(mode);
                assert_eq!(result.status.code(), Some(code));
                if mode == "failed" {
                    assert_eq!(result.stdout.len(), 4 * 1024 * 1024);
                    assert!(fixture.status(mode).contains("truncated"));
                }
                let receipt: serde_json::Value = serde_json::from_slice(
                    &fs::read(fixture.path(&format!("{id}/receipt"))).unwrap(),
                )
                .unwrap();
                assert_eq!(receipt[0]["id"], id);
                original.push(receipt[1]["Exited"].clone());
            }
            fixture.submit("foreign", "exit 8");
            assert_eq!(fixture.wait("foreign").status.code(), Some(8));
        }

        fs::write(fixture.path("workload-mode"), "hold").unwrap();
        let held = fixture.submit("held", &work);
        until(|| fixture.path("started").exists() && fixture.status("held").contains("running"));
        let queued = fixture.submit("same-invocation", &work);
        let unrelated = fixture.submit("cold", "printf 'cold\n' >> workload-order");
        let recent = fixture.recent();
        let details = |id: &str| {
            let mut lines = recent.lines();
            let row = lines.find(|line| line.starts_with(id)).unwrap();
            (row, lines.next().unwrap())
        };
        let (held_row, held_history) = details(&held);
        let (queued_row, queued_history) = details(&queued);
        let (unrelated_row, unrelated_history) = details(&unrelated);
        assert!(held_row.contains(" running ") && queued_row.contains(" queued "));
        assert!(unrelated_row.contains(" queued "));
        assert_eq!(held_history, queued_history);
        assert!(held_history.contains("admission_effect=none"));
        assert!(unrelated_history.contains("unknown (no matching retained receipts)"));
        if with_history {
            assert!(
                held_history.contains(
                    "3 receipts (1 exited zero, 1 failed, 1 signalled; TERM accepted on 0)"
                )
            );

            let observed_peaks: Vec<_> = original
                .iter()
                .filter_map(|receipt| receipt["observed_memory"]["bytes"].as_u64())
                .collect();
            let sample_count = observed_peaks.len();
            assert!(held_history.contains(&format!(
                "({sample_count}/3 samples; leader and waited descendants)"
            )));
            if let Some(peak) = observed_peaks.iter().max() {
                assert!(held_history.contains(&format!("wait4 peak RSS {peak} bytes")));
            } else {
                assert!(held_history.contains("wait4 peak RSS unknown"));
            }

            let recorded_wall: Vec<_> = original
                .iter()
                .filter_map(|receipt| {
                    let started = receipt["started_ms"].as_u64().filter(|start| *start != 0)?;
                    receipt["finished_ms"].as_u64()?.checked_sub(started)
                })
                .collect();
            assert!(
                held_history.contains(&format!("({}/3 samples); missing=", recorded_wall.len()))
            );
            if let Some(max) = recorded_wall.iter().max() {
                assert!(held_history.contains(&format!("recorded wall max {max} ms")));
            }
        } else {
            assert!(held_history.contains("unknown (no matching retained receipts)"));
        }

        assert_eq!(
            fs::read(fixture.path("workload-order")).unwrap(),
            b"match\n"
        );
        fs::write(fixture.path("release"), []).unwrap();
        assert!(fixture.wait("held").status.success());
        assert!(fixture.wait("same-invocation").status.success());
        assert!(fixture.wait("cold").status.success());
        assert_eq!(
            fs::read(fixture.path("workload-order")).unwrap(),
            b"match\nmatch\ncold\n"
        );
    }
}

#[test]
fn recent_audit_reports_wait_and_failure_without_workload_data() {
    let fixture = Fixture::new();
    assert!(fixture.recent().is_empty());
    let holder = fixture.submit("holder", GATE);
    until(|| fixture.path("started").exists() && fixture.status("holder").contains("running"));

    let failure = successful_text(
        fixture
            .request("submit", "failure")
            .env("SENTINEL", "secret-environment")
            .args([
                "--owner",
                "secret-owner",
                "--",
                "/bin/sh",
                "-c",
                "test \"$SENTINEL:$1\" = secret-environment:secret-argument || exit 97; \
                 printf secret-stdout; printf secret-stderr >&2; exit 101",
                "script",
                "secret-argument",
            ])
            .output()
            .unwrap(),
    );
    let failure = failure.trim();

    let original_active = successful_text(fixture.command().arg("status").output().unwrap());
    let original_job = fixture.status("failure");
    let waiting = fixture.recent();
    assert!(waiting.starts_with(&format!("{holder} running ")));
    assert!(waiting.contains(&format!(
        "{failure} queued reason=slot-occupied waiting_ms="
    )));
    assert_eq!(
        successful_text(fixture.command().arg("status").output().unwrap()),
        original_active
    );
    assert_eq!(fixture.status("failure"), original_job);

    fs::write(fixture.path("release"), b"").unwrap();
    let result = fixture.wait("failure");
    assert_eq!(result.status.code(), Some(101));
    assert_eq!(result.stdout, b"secret-stdout");
    assert_eq!(result.stderr, b"secret-stderr");

    // A per-request directory scan would try to read an unrelated record here.
    fs::write(
        fixture.path("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.json"),
        b"invalid",
    )
    .unwrap();
    let recent = fixture.recent();
    let audit = fixture.status("failure");
    let submitted = audit_number(&audit, "submitted_ms");
    let granted = audit_number(&audit, "granted_ms");
    let started = audit_number(&audit, "started_ms");
    let finished = audit_number(&audit, "finished_ms");
    assert!(recent.starts_with(&format!(
        "{failure} exited code=101 reason=slot-occupied wait_ms={} started_ms={started} finished_ms={finished}\n",
        granted - submitted,
    )));
    assert_eq!(recent.lines().count(), 2);
    assert_eq!(fixture.status("failure"), audit);

    let mut stream = UnixStream::connect(fixture.path("control.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    writeln!(stream, r#""Recent""#).unwrap();
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).unwrap();
    assert!(reply.contains(failure));
    for text in [&waiting, &recent, &reply] {
        assert!(!text.contains("secret-"), "{text}");
    }
}

fn audit_number(line: &str, name: &str) -> u64 {
    line.split_whitespace()
        .filter_map(|word| word.split_once('='))
        .find_map(|(key, value)| (key == name).then(|| value.parse().unwrap()))
        .unwrap()
}

#[test]
fn verified_reboot_bounds_capture_retention_without_inventing_an_outcome() {
    use serde_json::json;

    let mut fixture = Fixture::new();
    let root = fixture.root.path().to_path_buf();
    let read = |id: &str| {
        serde_json::from_slice::<serde_json::Value>(
            &fs::read(root.join(format!("{id}.json"))).unwrap(),
        )
        .unwrap()
    };
    let script = format!("printf once >> starts; {}", held_build());
    let seed = fixture.submit("seed", &script);
    until(|| fixture.path("started").exists());
    let mut grant = read(&seed);
    let current_boot = grant["boot"].clone();
    let tick = grant["boot"]["boot"][0].as_u64().unwrap();
    grant["boot"]["boot"][0] = json!(tick ^ 1);
    fs::write(fixture.path("release"), []).unwrap();
    assert_eq!(fixture.wait("seed").status.code(), Some(7));
    // Prepare synthetic disk images for both sides of the reboot release commit.
    fixture.stop();
    let [fresh, durable, unreadable, exact, attested, late] =
        ["a", "b", "c", "d", "e", "f"].map(|letter| letter.repeat(32));

    for (index, id) in [&fresh, &durable, &unreadable, &exact, &attested, &late]
        .into_iter()
        .enumerate()
    {
        let mut record = grant.clone();
        record["nonce"] = serde_json::to_value([index as u8 + 1; 16]).unwrap();
        if id != &fresh {
            let origin = if id == &attested {
                json!({"Operator": {"offer": "f".repeat(32), "peer_uid": 1}})
            } else {
                record["release_boot"] = current_boot.clone();
                json!("VerifiedReboot")
            };
            let released_ms = if id == &late { 1 } else { 3 };
            record["release"] = json!({"origin": origin, "released_ms": released_ms});
        }
        fs::write(
            root.join(format!("{id}.json")),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        fs::write(root.join(format!("{id}.out")), b"original").unwrap();
        fs::write(root.join(format!("{id}.err")), b"diagnostic").unwrap();
        fs::create_dir(root.join(id)).unwrap();
    }
    fs::write(root.join("release-intent"), &durable).unwrap();
    let receipt = |id: &str, finished| {
        json!([{"id": id, "nonce": read(id)["nonce"]}, {"Exited": {
            "outcome": {"Exit": 17}, "captures": [
                {"seen": 8, "kept": 8, "state": "Complete"},
                {"seen": 10, "kept": 10, "state": "Complete"}
            ], "started_ms": 2, "finished_ms": finished, "cancel_requested": null
        }}])
    };
    fs::write(
        root.join(&exact).join("receipt"),
        serde_json::to_vec(&receipt(&exact, 4)).unwrap(),
    )
    .unwrap();
    let unreadable_path = root.join(&unreadable).join("receipt");
    fs::create_dir(&unreadable_path).unwrap();
    fixture.start();
    let wait = |fixture: &Fixture, id| fixture.command().args(["wait", id]).output().unwrap();
    let known = wait(&fixture, &exact);
    assert_eq!(
        (
            known.status.code(),
            known.stdout.as_slice(),
            known.stderr.as_slice()
        ),
        (Some(17), b"original".as_slice(), b"diagnostic".as_slice())
    );
    assert!(!root.join("release-intent").exists());
    let recent = fixture.recent();
    for id in [&fresh, &durable, &late] {
        assert!(recent.contains(&format!("{id} launch-unknown (slot released)")));
    }
    for id in [&unreadable, &attested] {
        assert!(!recent.contains(id));
    }

    let fill = 16 - recent.lines().count();
    assert!((1..16).contains(&fill));
    for index in 0..16 {
        if index == fill {
            let full = fixture.recent();
            assert_eq!(full.lines().count(), 16);
            assert!(full.lines().last().unwrap().starts_with(&late));
            let newest = fixture.status(&format!("newer-{}", index - 1));
            let finished = audit_number(&newest, "finished_ms") + 1;
            fs::write(
                root.join(&late).join("receipt"),
                serde_json::to_vec(&receipt(&late, finished)).unwrap(),
            )
            .unwrap();
            let result = wait(&fixture, &late);
            assert_eq!(
                (
                    result.status.code(),
                    result.stdout.as_slice(),
                    result.stderr.as_slice()
                ),
                (Some(17), b"original".as_slice(), b"diagnostic".as_slice())
            );
            let settled = fixture.recent();
            assert!(settled.starts_with(&format!("{late} exited code=17")));
            assert_eq!(settled.lines().count(), 16);
            assert_eq!(
                settled
                    .lines()
                    .filter(|line| line.starts_with(&late))
                    .count(),
                1
            );
            assert!(read(&late)["audit"].is_object());
        }
        let key = format!("newer-{index}");
        fixture.submit(&key, "true");
        assert!(fixture.wait(&key).status.success());
    }
    assert!(
        [&fresh, &durable]
            .into_iter()
            .all(|id| read(id)["audit"].is_null()),
        "nonce-bearing reboot release remained in capture retention: fresh={}, replayed={}",
        read(&fresh)["audit"].is_object(),
        read(&durable)["audit"].is_object(),
    );
    fixture.stop();
    fixture.start();
    let recent = fixture.recent();
    assert_eq!(recent.lines().count(), 16);
    for (index, id) in [&fresh, &durable].into_iter().enumerate() {
        assert!(!recent.contains(id));
        let saved = read(id);
        assert_eq!(saved["phase"], "Granted");
        assert_eq!(saved["release"]["origin"], "VerifiedReboot");
        assert_eq!(saved["release_boot"], current_boot);
        assert_eq!(saved["boot"], grant["boot"]);
        assert_eq!(saved["fingerprint"], grant["fingerprint"]);
        assert_eq!(
            saved["nonce"],
            serde_json::to_value([index as u8 + 1; 16]).unwrap()
        );
        assert!(saved["audit"].is_null());
        assert!(
            !root.join(format!("{id}.out")).exists() && !root.join(format!("{id}.err")).exists()
        );
        let retry = fixture
            .command()
            .args(["run", "--key", id, "--", "/bin/sh", "-c", &script])
            .output()
            .unwrap();
        assert_eq!(retry.status.code(), Some(125));
        assert!(String::from_utf8_lossy(&retry.stderr).contains("launch-unknown"));
    }
    for id in [&unreadable, &attested] {
        assert_eq!(read(id)["phase"], "Granted");
        assert!(read(id)["audit"].is_object());
        assert_eq!(
            fs::read(root.join(format!("{id}.out"))).unwrap(),
            b"original"
        );
    }
    let saved = read(&exact);
    assert_eq!(saved["phase"]["Exited"]["outcome"]["Exit"], 17);
    assert!(saved["audit"].is_null());
    assert_eq!(fs::read(root.join("starts")).unwrap(), b"once");

    fs::remove_dir(&unreadable_path).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut wrong = receipt(&unreadable, now);
    wrong[0]["nonce"][0] = json!(0);
    fs::write(&unreadable_path, serde_json::to_vec(&wrong).unwrap()).unwrap();
    let unverified = wait(&fixture, &unreadable);
    assert_eq!(unverified.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&unverified.stderr).contains("launch-unknown"));
    assert_eq!(read(&unreadable)["phase"], "Granted");
    fs::write(
        &unreadable_path,
        serde_json::to_vec(&receipt(&unreadable, now)).unwrap(),
    )
    .unwrap();
    let recovered = wait(&fixture, &unreadable);
    assert_eq!(
        (
            recovered.status.code(),
            recovered.stdout.as_slice(),
            recovered.stderr.as_slice()
        ),
        (Some(17), b"original".as_slice(), b"diagnostic".as_slice())
    );
    assert_eq!(read(&unreadable)["release"]["origin"], "VerifiedReboot");
}

#[test]
fn failed_request_writes_do_not_interrupt_an_unrelated_build() {
    let fixture = Fixture::new();
    fixture.submit("active-key", &held_build());
    until(|| fixture.path("started").exists());

    let lookup_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let invalid_record = fixture.path(&format!("{lookup_id}.json"));
    fs::create_dir(&invalid_record).unwrap();
    let response = fixture
        .command()
        .args(["status", lookup_id])
        .output()
        .unwrap();
    fs::remove_dir(invalid_record).unwrap();
    assert_eq!(response.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&response.stderr).contains("request failed"));

    let submit_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let cancelled_script = "touch cancellation-should-not-launch";
    let queued_id = fixture.submit("pending-key", cancelled_script);
    fixture.submit("next-key", "test -f finished && printf next");
    let request = serde_json::json!({"Submit": {
        "id": submit_id,
        "invocation": {
            "cwd": fixture.root.path().as_os_str().as_bytes(),
            "argv": [b"/bin/true".as_slice()],
            "env": []
        }
    }});
    // Keep the control connection open while the state directory briefly rejects new files.
    let mut stream = UnixStream::connect(fixture.path("control.sock")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut cancel_stream = UnixStream::connect(fixture.path("control.sock")).unwrap();
    cancel_stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    fs::set_permissions(fixture.root.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let response = (|| -> std::io::Result<(String, String)> {
        writeln!(stream, "{request}")?;
        let mut response = String::new();
        BufReader::new(&mut stream).read_line(&mut response)?;
        writeln!(cancel_stream, r#"{{"Cancel":{{"id":"{queued_id}"}}}}"#)?;
        let mut cancellation = String::new();
        BufReader::new(&mut cancel_stream).read_line(&mut cancellation)?;
        Ok((response, cancellation))
    })();
    fs::set_permissions(fixture.root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let (response, cancellation) = response.unwrap();
    assert!(
        response.contains("could not confirm acceptance"),
        "{response}"
    );
    assert!(!fixture.path(&format!("{submit_id}.json")).exists());
    assert!(
        cancellation.contains("cancellation could not be confirmed"),
        "{cancellation}"
    );
    assert!(
        cancellation.contains("this job will not launch"),
        "{cancellation}"
    );
    assert!(fixture.status("active-key").contains("running pid="));
    assert!(
        fixture
            .status("pending-key")
            .contains("cancellation-pending")
    );
    assert!(fixture.status("next-key").contains(" queued "));
    let pending_wait = fixture.wait("pending-key");
    assert_eq!(pending_wait.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&pending_wait.stderr).contains("cancellation-pending"));
    let pending_retry = fixture
        .request("submit", "pending-key")
        .args(["--", "/bin/sh", "-c", cancelled_script])
        .output()
        .unwrap();
    assert_eq!(pending_retry.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&pending_retry.stderr).contains("cancellation-pending"));

    fs::write(fixture.path("release"), b"").unwrap();
    let held = fixture.wait("active-key");
    assert_eq!(held.status.code(), Some(7));
    assert_eq!(held.stdout, b"stdout\0\xff");
    assert_eq!(successful_text(fixture.wait("next-key")), "next");
    assert!(!fixture.path("cancellation-should-not-launch").exists());
    assert_eq!(
        successful_text(fixture.request("cancel", "pending-key").output().unwrap()).trim(),
        format!("{queued_id} cancelled")
    );
    assert_eq!(fixture.submit("pending-key", cancelled_script), queued_id);
}

#[test]
fn history_prune_failure_does_not_block_durable_cancellation_or_other_jobs() {
    let mut fixture = Fixture::new();
    let oldest = fixture.submit("oldest", "printf retained");
    assert_eq!(successful_text(fixture.wait("oldest")), "retained");
    for index in 0..15 {
        let key = format!("retention-{index}");
        fixture.submit(&key, "true");
        successful_text(fixture.wait(&key));
    }
    let blocked_output = fixture.path(&format!("{oldest}.err"));
    fs::remove_file(&blocked_output).unwrap();
    fs::create_dir(&blocked_output).unwrap();

    fixture.submit("active-key", &held_build());
    until(|| fixture.path("started").exists());
    let cancelled = fixture.submit("cancelled-key", "touch cancellation-should-not-launch");
    fixture.submit("next-key", "test -f finished && printf next");
    assert_eq!(
        successful_text(fixture.request("cancel", "cancelled-key").output().unwrap()).trim(),
        format!("{cancelled} cancelled")
    );

    fs::write(fixture.path("release"), b"").unwrap();
    assert_eq!(fixture.wait("active-key").status.code(), Some(7));
    assert_eq!(successful_text(fixture.wait("next-key")), "next");
    assert!(fixture.status("oldest").contains("submitted_ms="));
    assert!(!fixture.path(&format!("{oldest}.out")).exists());
    let expired = fixture.status("retention-0");
    assert!(expired.contains("output-expired"));
    assert!(!expired.contains("submitted_ms="));
    assert!(!fixture.path("cancellation-should-not-launch").exists());

    fixture.stop();
    fixture.start();
    assert!(fixture.status("oldest").contains("submitted_ms="));
    fixture.submit("last-key", "true");
    assert!(fixture.wait("last-key").status.success());

    fs::remove_dir(blocked_output).unwrap();
    fixture.stop();
    fixture.start();
    let expired = fixture.status("oldest");
    assert!(expired.contains("output-expired"));
    assert!(!expired.contains("submitted_ms="));
}

#[test]
fn capture_setup_failure_keeps_a_definite_errno_and_does_not_launch() {
    let fixture = Fixture::new();
    let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let existing_output = fixture.path(&format!("{id}.err"));
    fs::write(&existing_output, b"existing file").unwrap();
    let result = fixture
        .command()
        .args([
            "run",
            "--key",
            id,
            "--",
            "/bin/sh",
            "-c",
            "touch unexpected-start",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(125));
    assert!(result.stdout.is_empty());
    let expected = std::io::Error::from_raw_os_error(libc::EEXIST);
    let status = successful_text(fixture.command().args(["status", id]).output().unwrap());
    assert!(
        status.contains(&format!("spawn-failed ({expected})")),
        "{status}"
    );
    assert!(!fixture.path("unexpected-start").exists());
    assert!(!fixture.path(&format!("{id}.out")).exists());
    assert_eq!(fs::read(existing_output).unwrap(), b"existing file");
    fixture.submit("next-key", "true");
    assert!(fixture.wait("next-key").status.success());
}

#[test]
fn definite_spawn_failure_and_signal_preserve_next_job_admission() {
    let fixture = Fixture::new();
    let overlong_program = fixture.path(&"x".repeat(libc::PATH_MAX as usize));
    let overlong_errno = Command::new(&overlong_program)
        .arg0(&overlong_program)
        .current_dir(fixture.root.path().canonicalize().unwrap())
        .env_clear()
        .env(ENV, fixture.root.path())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect_err("the overlong path must fail to spawn")
        .raw_os_error()
        .expect("spawn failure must carry an OS error");
    for (key, program, errno) in [
        ("missing-key", fixture.path("missing-program"), libc::ENOENT),
        ("overlong-key", overlong_program, overlong_errno),
    ] {
        let rejected = fixture
            .request("run", key)
            .arg("--")
            .arg(program)
            .output()
            .unwrap();
        assert_eq!(rejected.status.code(), Some(125));
        let state = fixture.status(key);
        assert!(
            state.contains("spawn-failed") && state.contains(&format!("os error {errno})")),
            "{key} should record OS error {errno}: {state}"
        );
    }

    let preflight_id = "cccccccccccccccccccccccccccccccc";
    let occupied_output = fixture.path(&format!("{preflight_id}.out"));
    fs::create_dir(&occupied_output).unwrap();
    let rejected = fixture
        .command()
        .args(["run", "--key", preflight_id, "--", "/bin/true"])
        .output()
        .unwrap();
    fs::remove_dir(occupied_output).unwrap();
    assert_eq!(rejected.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("spawn-failed"));

    fixture.submit("sig-key", "kill -TERM $$");
    assert_eq!(fixture.wait("sig-key").status.code(), Some(143));
    assert!(fixture.status("sig-key").contains("signaled signal=15"));
    fixture.submit("ok-key", "true");
    assert!(fixture.wait("ok-key").status.success());
}

#[test]
fn unissued_owner_handoff_spends_only_the_failed_key() {
    let mut fixture = Fixture::stopped();
    let daemon = fixture.path("isolated-daemon");
    fs::copy(BIN, &daemon).unwrap();
    fixture.start_with(&daemon);
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o600)).unwrap();

    let run = || {
        fixture
            .request("run", "unissued-key")
            .args(["--", "/bin/sh", "-c", "touch unexpected-start"])
            .output()
            .unwrap()
    };
    let failure = run();
    assert_eq!(failure.status.code(), Some(125));
    let error = String::from_utf8(failure.stderr).unwrap();
    assert!(
        error.contains("spawn-failed") && error.contains(&format!("os error {}", libc::EACCES)),
        "{error}"
    );
    let id = fixture.key("unissued-key");
    let record_path = fixture.path(&format!("{id}.json"));
    let terminal = fs::read(&record_path).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&terminal).unwrap();
    assert_eq!(record["phase"]["SpawnFailed"], libc::EACCES);
    assert!(record["nonce"].is_array() && record["audit"]["finished_ms"].is_u64());
    assert!(record["audit"]["started_ms"].is_null());
    for artifact in [id.clone(), format!("{id}.out"), format!("{id}.err")] {
        assert!(!fixture.path(&artifact).exists());
    }

    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700)).unwrap();
    let retry = run();
    assert_eq!(retry.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&retry.stderr).contains("spawn-failed"));
    assert_eq!(fs::read(record_path).unwrap(), terminal);
    assert!(!fixture.path("unexpected-start").exists());
    fixture.submit("successor-key", "printf successor");
    assert_eq!(successful_text(fixture.wait("successor-key")), "successor");
}

#[test]
fn explicit_cancel_of_live_leader_records_real_signal_and_output() {
    let fixture = Fixture::new();
    let script = "printf before; printf diagnostic >&2; : > started; exec /bin/sleep 8";
    let id = fixture.submit("active-key", script);
    until(|| fixture.path("started").exists());
    let cancel = fixture.request("cancel", "active-key").output().unwrap();
    assert!(successful_text(cancel).contains("cancel_requested=term signalled"));
    until(|| fixture.status("active-key").contains("signaled signal=15"));
    let result = fixture.wait("active-key");
    assert_eq!(result.status.code(), Some(143));
    assert_eq!(result.stdout, b"before");
    assert_eq!(result.stderr, b"diagnostic");
    let status = fixture.status("active-key");
    assert!(status.contains("signaled signal=15 cancel_requested=term signalled"));
    #[cfg(target_os = "macos")]
    assert!(status.contains("observed memory: Darwin wait4 peak RSS"));
    let stopped = successful_text(fixture.request("cancel", "active-key").output().unwrap());
    assert!(stopped.contains("signaled signal=15 cancel_requested=term signalled"));
    assert_eq!(fixture.submit("active-key", script), id);
}

#[test]
fn explicit_cancel_reaches_pipe_closed_helper_after_leader_exit_only_once() {
    let mut fixture = Fixture::new();
    fixture.submit("old-key", "true");
    until(|| fixture.status("old-key").contains("exited code=0"));
    let script = format!(
        r#"printf retained; printf diagnostic >&2;
           (
               exec >/dev/null 2>&1
               trap 'printf "term\n" >> terms' TERM
               {GATE}
               : > finished
           ) &
           until [ -f started ]; do /bin/sleep 0.01; done
           exit 23"#,
    );
    let mut waiter = fixture
        .request("run", "active-key")
        .args(["--", "/bin/sh", "-c", &script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until(|| fixture.path("started").exists());
    let id = fixture.key("active-key");
    let running = fixture.status("active-key");
    let pid = running
        .split_whitespace()
        .find_map(|part| part.strip_prefix("pid="))
        .expect("active job has a private group");
    until(|| {
        let output = Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        !output.status.success()
            || String::from_utf8_lossy(&output.stdout)
                .trim()
                .starts_with('Z')
    });
    waiter.kill().unwrap();
    assert!(!waiter.wait().unwrap().success());
    fixture.submit("next-key", "test -f finished && printf next");
    let unknown = fixture
        .command()
        .args(["cancel", "ffffffffffffffffffffffffffffffff"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown job ID"));
    let terminal = fixture.request("cancel", "old-key").output().unwrap();
    assert_eq!(terminal.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&terminal.stderr).contains("job already finished"));

    // Give the owner several polls with an exited leader and both output pipes closed.
    thread::sleep(Duration::from_millis(300));
    assert!(!fixture.path("terms").exists());
    assert!(fixture.status("next-key").contains(" queued "));
    let cancel = || successful_text(fixture.request("cancel", "active-key").output().unwrap());
    let first = cancel();
    assert!(first.contains("cancel_requested=term signalled"), "{first}");
    until(|| fixture.path("terms").exists());
    for _ in 0..3 {
        assert_eq!(cancel(), first);
    }
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read(fixture.path("terms")).unwrap(), b"term\n");
    let held_status = fixture.status("active-key");
    assert!(held_status.contains(" cancelling "));
    assert!(!held_status.contains("observed memory:"));
    assert!(!fixture.path(&format!("{id}/receipt")).exists());
    assert!(fixture.status("next-key").contains(" queued "));

    fs::write(fixture.path("release"), b"").unwrap();
    until(|| fixture.status("active-key").contains("exited code=23"));
    until(|| fixture.status("next-key").contains("exited code=0"));
    let result = fixture.wait("active-key");
    assert_eq!(
        (result.status.code(), result.stdout, result.stderr),
        (Some(23), b"retained".to_vec(), b"diagnostic".to_vec())
    );
    assert_eq!(successful_text(fixture.wait("next-key")), "next");
    fixture.stop();
    fixture.start();
    let terminal = fixture.status("active-key");
    assert!(
        terminal.contains("exited code=23 cancel_requested=term signalled"),
        "{terminal}"
    );
    let retry = successful_text(fixture.request("cancel", "active-key").output().unwrap());
    assert!(retry.contains("exited code=23 cancel_requested=term signalled"));
    assert_eq!(fixture.submit("active-key", &script), id);
    let result = fixture
        .request("run", "active-key")
        .args(["--", "/bin/sh", "-c", &script])
        .output()
        .unwrap();
    assert_eq!(
        (result.status.code(), result.stdout, result.stderr),
        (Some(23), b"retained".to_vec(), b"diagnostic".to_vec())
    );
    assert_eq!(fs::read(fixture.path("terms")).unwrap(), b"term\n");
}

#[cfg(target_os = "macos")]
#[test]
fn rejected_term_stays_rejected_in_the_darwin_cli() {
    let probe = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/design/code-proof/cancel_delivery.py"
    );
    let output = Command::new("python3").args([probe, BIN]).output().unwrap();
    successful_text(output);
}
