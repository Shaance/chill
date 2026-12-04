use std::{
    ffi::CString,
    fs::{self, DirBuilder},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, PermissionsExt, symlink},
    },
    path::Path,
    process::Command,
};

use serde_json::{Value, json};

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_chill"));
    command
        .env("CHILL_STATE_DIR", root)
        .env_remove("WORKSTATION_COORDINATOR_STATE_DIR")
        .arg("incident");
    command
}

fn read(command: &mut Command) -> Value {
    let output = command.output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SENTINEL"));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn pressure_directory(root: &Path) -> std::path::PathBuf {
    let pressure = root.join("pressure");
    DirBuilder::new().mode(0o700).create(&pressure).unwrap();
    pressure
}

fn private_root() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn padded_report(report: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(report).unwrap();
    assert!(bytes.len() < 512 * 1024);
    bytes.resize(512 * 1024, b' ');
    bytes
}

fn fifo(path: &Path) {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: The path is NUL-terminated and names a fresh fixture path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

fn observation(mono_us: Option<u64>) -> Value {
    json!({"sampled_unix_ms": 42, "mono_us": mono_us, "level": "warning", "paging": {
        "state": "observed", "interval_us": 4_000_000, "page_bytes": 16_384,
        "swap_in_pages": 8, "swap_out_pages": 0,
        "swap_in_bytes_per_sec": 32_768.0, "swap_out_bytes_per_sec": 0.0,
    }})
}

fn event(epoch: &str, event: Value) -> Value {
    json!({"epoch": epoch, "epoch_unix_ms": 1, "event": event})
}

fn decision(episode: u64, follow_up: Value) -> Value {
    json!({"kind": "dry_decision", "episode": episode, "reason": "empty_queue_in_open_pressure_episode",
           "entry_confirmed": observation(Some(10)), "decision_sample": observation(Some(20)),
           "queue": {"held": 0, "queued": 0}, "owner_eligibility": "not_consulted", "action": null,
           "ran": false, "next_target_mono_us": 21, "next_comparable": follow_up, "unknown_follow_ups": null})
}

const FIRST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn history(epoch: &str, state: &str, last: Value, open: Option<u64>, events: Vec<Value>) -> Value {
    json!({"schema_version":1, "basis":"historical_observation",
        "verified_present_health":false, "retained_history_authenticated":false,
        "monitor_epoch":epoch, "monitor_epoch_unix_ms":1, "observed_state":state,
        "last_sample":last, "open_episode":open, "events":events,
        "development_defaults":{"entry_samples":4, "active_windows":2, "active_bytes_per_second":1048576,
            "interval_ms":4000, "maximum_window_us":12000000, "recovery_samples":5}})
}

#[test]
fn incident_missing_and_empty_history_do_not_require_a_daemon_or_claim_health() {
    let root = private_root();
    let empty = read(&mut command(root.path()));
    assert_eq!(empty["observer"], "no_records");
    assert_eq!(empty["present_pressure"], "unknown");
    assert_eq!(empty["episodes"], json!([]));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);

    let file = pressure_directory(root.path()).join("monitor.json");
    fs::write(&file, br#"{"schema_version":1,"events":[]}"#).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    let mut normal = observation(Some(4_000_000));
    normal["level"] = json!("normal");
    let mut retained = history(
        FIRST,
        "healthy",
        normal,
        None,
        vec![event(
            FIRST,
            json!({"kind":"started","previous_report_ignored":true}),
        )],
    );
    let contents = serde_json::to_vec(&retained).unwrap();
    fs::write(&file, &contents).unwrap();
    let quiet = read(&mut command(root.path()));
    assert_eq!(quiet["observer"], "historical");
    assert_eq!(quiet["present_pressure"], "unknown");
    assert_eq!(quiet["coverage"]["latest"], "quiet_at_latest_reading");
    assert_eq!(quiet["coverage"]["current_epoch_start_retained"], true);
    assert_eq!(quiet["coverage"]["previous_report_ignored"], true);
    assert_eq!(quiet["episodes"], json!([]));
    assert_eq!(fs::read(&file).unwrap(), contents);
    let mut inconsistent = retained.clone();
    inconsistent["last_sample"]["paging"]["swap_out_pages"] = json!(1024);
    inconsistent["last_sample"]["paging"]["swap_out_bytes_per_sec"] = json!(4_194_304.0);
    fs::write(&file, serde_json::to_vec(&inconsistent).unwrap()).unwrap();
    assert_eq!(
        read(&mut command(root.path()))["coverage"]["latest"],
        "unknown"
    );

    let mut gap = observation(Some(20_000_000));
    gap["paging"] = json!({"state":"unknown","reason":"gap"});
    retained["last_sample"] = gap.clone();
    retained["observed_state"] = json!("unknown");
    retained["events"].as_array_mut().unwrap().push(event(
        FIRST,
        json!({"kind":"evidence_unknown","observation":gap}),
    ));
    fs::write(&file, serde_json::to_vec(&retained).unwrap()).unwrap();
    let unknown = read(&mut command(root.path()));
    assert_eq!(unknown["coverage"]["latest"], "unknown");
    assert_eq!(
        unknown["coverage"]["latest_observation"]["paging"]["reason"],
        "gap"
    );
    assert_eq!(
        unknown["coverage"]["current_epoch_evidence_changes"][0]["state"],
        "unknown"
    );
    assert_eq!(unknown["episodes"], json!([]));
}

#[test]
fn incident_only_pairs_events_in_the_same_monitor_epoch() {
    let root = private_root();
    let file = pressure_directory(root.path()).join("monitor.json");
    let mut r = history(
        SECOND,
        "episode",
        observation(Some(70)),
        Some(1),
        vec![
            event(
                FIRST,
                json!({"kind":"episode_opened","episode": 1,"evidence": vec![observation(Some(10));4]}),
            ),
            event(
                FIRST,
                decision(
                    1,
                    json!({"state":"observed","observation": observation(Some(30))}),
                ),
            ),
            event(
                FIRST,
                json!({"kind":"episode_closed","episode": 1,"evidence": vec![observation(Some(40));5], "decision_recorded":true}),
            ),
            event(
                "cccccccccccccccccccccccccccccccc",
                decision(
                    2,
                    json!({"state":"observed","observation": observation(None)}),
                ),
            ),
            event(
                "dddddddddddddddddddddddddddddddd",
                decision(3, json!({"state":"restarted"})),
            ),
            event(SECOND, decision(1, json!({"state":"pending"}))),
        ],
    );
    fs::write(&file, serde_json::to_vec(&r).unwrap()).unwrap();
    let view = read(&mut command(root.path()));
    let episodes = view["episodes"].as_array().unwrap();
    assert_eq!(episodes.len(), 4);
    let first = &episodes[0];
    assert_eq!(first["status"], "closed_in_history");
    assert_eq!(first["opened"]["mono_us"], 10);
    assert_eq!(first["closed"]["mono_us"], 40);
    assert_eq!(first["opening_evidence"].as_array().unwrap().len(), 4);
    assert_eq!(first["closing_evidence"].as_array().unwrap().len(), 5);
    assert_eq!(view["latest_epoch_entry_rule"]["active_windows"], 2);
    assert_eq!(first["decision"]["queue"], json!({"held":0,"queued":0}));
    assert_eq!(first["decision"]["observer_action"], "none");
    assert_eq!(
        first["decision"]["reason"],
        "empty_queue_in_open_pressure_episode"
    );
    assert_eq!(first["owner_action"], "unknown");
    assert_eq!(
        first["decision"]["next_comparable_after_decision"]["observation"]["mono_us"],
        30
    );
    assert_eq!(first["post_close_follow_up"], "not_tracked_by_producer");
    assert_eq!(view["coverage"]["current_epoch_start_retained"], false);
    assert!(view["coverage"]["previous_report_ignored"].is_null());
    assert_eq!(episodes[1]["status"], "ended_without_recorded_closure");
    assert_eq!(episodes[2]["status"], "ended_without_recorded_closure");
    assert_eq!(episodes[3]["status"], "open_in_latest_report");
    for (episode, state) in episodes[1..]
        .iter()
        .zip(["unknown", "monitor_restarted", "none_yet"])
    {
        assert!(episode["opened"].is_null() && episode["closed"].is_null());
        assert!(episode.get("post_close_follow_up").is_none());
        assert_eq!(episode["opening_context"], "opening_not_retained");
        assert_eq!(episode["decision"]["opening_confirmation"]["mono_us"], 10);
        assert_eq!(
            episode["decision"]["next_comparable_after_decision"]["state"],
            state
        );
    }
    assert!(!view.to_string().contains(FIRST));

    for time in [20, 50] {
        let mut contradictory = r.clone();
        contradictory["events"][1]["event"]["next_comparable"]["observation"]["mono_us"] =
            json!(time);
        fs::write(&file, serde_json::to_vec(&contradictory).unwrap()).unwrap();
        assert_eq!(
            read(&mut command(root.path()))["episodes"][0]["decision"]["next_comparable_after_decision"]
                ["state"],
            "unknown"
        );
    }
    for (index, state) in [(1, "pending"), (1, "restarted"), (3, "pending")] {
        let mut contradictory = r.clone();
        contradictory["events"][index]["event"]["next_comparable"] = json!({"state":state});
        fs::write(&file, serde_json::to_vec(&contradictory).unwrap()).unwrap();
        assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    }
    let mut reordered = r.clone();
    reordered["events"].as_array_mut().unwrap().swap(0, 1);
    fs::write(&file, serde_json::to_vec(&reordered).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    let mut inverted = r.clone();
    inverted["events"][1]["event"]["entry_confirmed"]["mono_us"] = json!(21);
    fs::write(&file, serde_json::to_vec(&inverted).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    let mut zero_id = r.clone();
    zero_id["events"][0]["event"]["episode"] = json!(0);
    fs::write(&file, serde_json::to_vec(&zero_id).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");

    r["open_episode"] = json!(2);
    fs::write(&file, serde_json::to_vec(&r).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");

    r["open_episode"] = json!(1);
    r["events"][5]["event"]["next_comparable"] = json!({"state":"restarted"});
    fs::write(&file, serde_json::to_vec(&r).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");

    r["events"][5]["event"]["next_comparable"] = json!({"state":"pending"});
    r["events"][2]["event"]["decision_recorded"] = json!(false);
    fs::write(&file, serde_json::to_vec(&r).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
}

#[test]
fn incident_nominated_sample_has_its_own_interval_and_no_join() {
    let root = private_root();
    let sample = root.path().join("attempt-SENTINEL.json");
    let r = json!({"session":"SESSION_SENTINEL", "boot":"BOOT_SENTINEL", "ownership":"inferred",
                   "coverage":{"selected":1,"attributable":1,"reason":null}, "requested_interval_seconds":6,
                   "process":{"elapsed_ns":7000000000u64,"cpu_ns":112,"footprint_start_bytes":null,
                              "footprint_end_bytes":0,"identity":"PID_SENTINEL"}});
    fs::write(&sample, serde_json::to_vec(&r).unwrap()).unwrap();
    let mut cli = command(root.path());
    cli.arg("--attempt-report").arg(&sample);
    let view = read(&mut cli);
    let attempt = &view["nominated_attempt"];
    assert_eq!(attempt["correlation"], "not_correlatable");
    assert_eq!(attempt["ownership"], "inferred");
    assert_eq!(
        attempt["process"],
        json!({"elapsed_ns":7000000000u64,"cpu_ns":112,
        "footprint_start_bytes":null,"footprint_end_bytes":0,"requested_interval_seconds":6})
    );

    let mut invalid = r.clone();
    invalid["process"]["elapsed_ns"] = json!(0);
    fs::write(&sample, serde_json::to_vec(&invalid).unwrap()).unwrap();
    let view = read(&mut cli);
    assert!(view["nominated_attempt"]["process"].is_null());

    let mut multiple = r.clone();
    multiple["coverage"]["selected"] = json!(2);
    fs::write(&sample, serde_json::to_vec(&multiple).unwrap()).unwrap();
    assert!(read(&mut cli)["nominated_attempt"]["process"].is_null());

    let mut unowned = r.clone();
    unowned["ownership"] = json!("unknown");
    unowned["coverage"]["attributable"] = json!(0);
    unowned["coverage"]["reason"] = json!("REASON_SENTINEL");
    unowned["process"] = Value::Null;
    fs::write(&sample, serde_json::to_vec(&unowned).unwrap()).unwrap();
    let view = read(&mut cli);
    assert_eq!(view["nominated_attempt"]["ownership"], "unknown");
    assert!(view["nominated_attempt"]["process"].is_null());
    assert_eq!(
        view["nominated_attempt"]["reason"],
        "sample did not establish a process association"
    );

    fs::remove_file(&sample).unwrap();
    let target = root.path().join("valid-SENTINEL.json");
    fs::write(&target, serde_json::to_vec(&r).unwrap()).unwrap();
    symlink(&target, &sample).unwrap();
    assert!(read(&mut cli)["nominated_attempt"]["process"].is_null());
    fs::remove_file(&sample).unwrap();
    fifo(&sample);
    assert!(read(&mut cli)["nominated_attempt"]["process"].is_null());
    fs::remove_file(&sample).unwrap();
    fs::create_dir(&sample).unwrap();
    assert!(read(&mut cli)["nominated_attempt"]["process"].is_null());
    fs::remove_dir(&sample).unwrap();
    let mut bounded = padded_report(&r);
    fs::write(&sample, &bounded).unwrap();
    assert_eq!(read(&mut cli)["nominated_attempt"]["ownership"], "inferred");
    bounded.push(b' ');
    fs::write(&sample, &bounded).unwrap();
    assert!(read(&mut cli)["nominated_attempt"]["process"].is_null());
}

#[test]
fn incident_unavailable_input_is_silent_and_cannot_supply_live_evidence() {
    let root = private_root();
    let file = pressure_directory(root.path()).join("monitor.json");
    let valid = history(
        FIRST,
        "watching",
        observation(Some(20)),
        None,
        vec![event(
            FIRST,
            json!({"kind":"started","previous_report_ignored":false}),
        )],
    );
    let unrelated = root.path().join("SENTINEL");
    fs::write(&unrelated, serde_json::to_vec(&valid).unwrap()).unwrap();
    symlink(&unrelated, &file).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    fs::remove_file(&file).unwrap();
    fifo(&file);
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    fs::remove_dir(&file).unwrap();

    let mut unknown_version = valid.clone();
    unknown_version["schema_version"] = json!(2);
    fs::write(&file, serde_json::to_vec(&unknown_version).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");

    let mut bounded = padded_report(&valid);
    fs::write(&file, &bounded).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "historical");
    bounded.push(b' ');
    fs::write(&file, &bounded).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");

    let forged = history(
        FIRST,
        "episode",
        observation(Some(20)),
        Some(1),
        vec![event(FIRST, {
            let mut record = decision(1, json!({"state":"pending"}));
            record["action"] = json!("ACTION_SENTINEL");
            record
        })],
    );
    fs::write(&file, serde_json::to_vec(&forged).unwrap()).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
}

#[test]
fn incident_validates_queue_privacy_before_claiming_no_records() {
    let root = private_root();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "no_records");

    let other = private_root();
    let pressure = pressure_directory(other.path());
    let input = history(
        FIRST,
        "watching",
        observation(Some(20)),
        None,
        vec![event(
            FIRST,
            json!({"kind":"started","previous_report_ignored":false}),
        )],
    );
    fs::write(
        pressure.join("monitor.json"),
        serde_json::to_vec(&input).unwrap(),
    )
    .unwrap();
    let root_link = root.path().join("queue-link");
    symlink(other.path(), &root_link).unwrap();
    assert_eq!(read(&mut command(&root_link))["observer"], "historical");
    symlink(&pressure, root.path().join("pressure")).unwrap();
    assert_eq!(read(&mut command(root.path()))["observer"], "unavailable");
    fs::set_permissions(&pressure, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(read(&mut command(&root_link))["observer"], "unavailable");
}

#[test]
fn incident_job_is_read_only_and_rejects_non_key_arguments() {
    let root = private_root();
    let report = read(command(root.path()).args(["--job", FIRST]));
    assert_eq!(report["observer"], "no_records");
    #[cfg(target_os = "macos")]
    assert_eq!(report["job_survivors"]["state"], "not-recorded");
    #[cfg(not(target_os = "macos"))]
    assert_eq!(report["job_survivors"]["state"], "unsupported");
    assert_eq!(report["job_survivors"]["action"], "none");
    assert!(fs::read_dir(root.path()).unwrap().next().is_none());

    for args in [
        vec!["--job", "../outside"],
        vec!["--job", FIRST, "--attempt-report", "report.json"],
    ] {
        let output = command(root.path()).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn incident_projects_only_retained_evidence_for_the_settled_nonce() {
    let root = private_root();
    let path = root.path().join(format!("{FIRST}.json"));
    let nonce = [1u8; 16];
    let observation = root.path().join(format!(
        "observation.{FIRST}.01010101010101010101010101010101"
    ));
    let marker = [7u8; 32];
    let evidence = json!({
        "boot": {"host": marker, "boot": marker},
        "truncated": false,
        "ids": [{"pid": 42, "start_tvsec": 10, "start_tvusec": 0}],
    });
    let audit = json!({
        "slot_occupied": false, "submitted_ms": 1, "finished_ms": 2,
    });
    let mut row =
        json!({"fingerprint": "fixture", "phase": "Granted", "nonce": nonce, "audit": audit});
    let query = || read(command(root.path()).args(["--job", FIRST]))["job_survivors"].clone();
    let write_observation = |nonce| {
        let bytes = json!([{"id": FIRST, "nonce": nonce}, evidence]).to_string();
        fs::write(&observation, bytes).unwrap();
        fs::set_permissions(&observation, fs::Permissions::from_mode(0o600)).unwrap();
    };
    write_observation(nonce);
    fs::write(&path, row.to_string()).unwrap();
    assert_eq!(query()["state"], "not-recorded");

    row["phase"] = json!({"Exited": {"outcome": {"Exit": 0}, "truncated": false}});
    fs::write(&path, row.to_string()).unwrap();
    assert_eq!(query()["state"], "unknown-boot");
    assert_eq!(query()["coverage"], json!({"recorded": 1, "current": null}));

    write_observation([2; 16]);
    assert_eq!(query()["state"], "unavailable");
    write_observation(nonce);
    row["audit"] = Value::Null;
    fs::write(&path, row.to_string()).unwrap();
    assert_eq!(query()["state"], "diagnostics-not-retained");
}
