"""Exercise observation failure and late writes using a disposable macOS build."""

import json
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile

from launch_windows import A, build, replace_once
from overlap_fixture import cleanup, spawn_submit
from probe import kill_wait, until


RESERVE = """pub fn reserve(directory: &File, identity: &Identity) -> io::Result<File> {
    let name = observation_name(&identity.id, identity.nonce);"""
COLLISION = RESERVE + """
    if std::path::Path::new("make-observation-directory").exists() {
        // SAFETY: The test supplies a writable, disposable attempt directory.
        let made = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) };
        assert_eq!(made, 0);
    }
    if identity.id == "FIRST_FIXTURE_ID"
        && std::path::Path::new("delay-reservation").exists()
    {
        std::fs::write("reservation-entered", []).unwrap();
        let gate = std::path::Path::new("allow-observation");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !gate.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(gate.exists(), "optional reservation remained blocked");
    }""".replace("FIRST_FIXTURE_ID", A)
CONTROL_END = """    drop(listener);
    drop(socket);"""
CONTROL_BARRIER = """    if identity.id == "FIRST_FIXTURE_ID"
        && std::path::Path::new("hold-control-retirement").exists()
    {
        std::fs::write("control-retirement-entered", []).unwrap();
        let gate = std::path::Path::new("allow-control-retirement");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !gate.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(gate.exists(), "control retirement remained blocked");
    }
""".replace("FIRST_FIXTURE_ID", A) + CONTROL_END
DISCARD = "            let _ = storage::unlink_helper_observation(&root_fd, &identity.id, identity.nonce);"
DISCARD_OBSERVED = DISCARD + '\n            std::fs::write("discarded-late-reservation", []).unwrap();'
PUBLISH = """    if let Ok(bytes) = serde_json::to_vec(&(identity, observed))"""
BARRIER = """    let gate = std::path::Path::new("allow-observation");
    let delayed = identity.id == "FIRST_FIXTURE_ID" && !gate.exists();
    if delayed {
        std::fs::write("observation-entered", []).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !gate.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(gate.exists(), "optional fixture write remained blocked");
    }
""".replace("FIRST_FIXTURE_ID", A) + PUBLISH
PUBLISH_END = """        let _ = file.write_at(&bytes, 0);
    }
}"""
OBSERVED_END = """        let _ = file.write_at(&bytes, 0);
    }
    if delayed {
        std::fs::write("observation-returned", []).unwrap();
    }
}"""
READ_RECHECK = "        let Ok(latest) = read_record(&root, &name) else {"
READ_BARRIER = """        if std::env::var_os("WC_PROOF_HOLD_INCIDENT_READ").is_some() {
            std::fs::write("incident-entered", []).unwrap();
            let gate = std::path::Path::new("allow-incident");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !gate.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(gate.exists());
        }
""" + READ_RECHECK
WORK = "/bin/sleep 1.4 & wait; printf 'core-output\\n'; exit 7"
RETIRE_WORK = r"""
(
    : > workload-ready
    checks=0
    while [ ! -f release-workload ] && [ "$checks" -lt 600 ]; do
        /bin/sleep .05
        checks=$((checks + 1))
    done
    [ -f release-workload ] || exit 95
    # Keep a real group member around for the ordinary helper sampler.
    /bin/sleep 1.4
) &
wait "$!" || exit 95
printf 'core-output\n'
exit 7
"""


def run(binary, root, mode):
    root.mkdir(mode=0o700)
    gate = root / "allow-observation"
    if mode == "directory":
        (root / "make-observation-directory").touch()
        gate.touch()
    if mode == "late-reserve":
        (root / "delay-reservation").touch()
    if mode == "retire":
        (root / "hold-control-retirement").touch()
    env = {"CHILL_STATE_DIR": str(root)}
    opts = {"cwd": root, "env": env}
    daemon = subprocess.Popen([binary, "serve"], **opts)
    clients = {}
    original = None
    query = None
    query_gate = root / "allow-incident"
    workload_gate = root / "release-workload"
    control_gate = root / "allow-control-retirement"

    def command(*args, timeout=8):
        return subprocess.run([binary, *args], **opts, capture_output=True, timeout=timeout)

    def cli(*args, expected=0):
        result = command(*args)
        assert result.returncode == expected, result
        return result.stdout

    def submit(job, *argv):
        client = spawn_submit(
            clients, job, binary, argv, **opts, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        reply = client.communicate(timeout=8)
        assert client.returncode == 0, reply

    def request(message):
        with socket.socket(socket.AF_UNIX) as peer:
            peer.settimeout(5)
            peer.connect(str(root / "control.sock"))
            peer.sendall(json.dumps(message).encode() + b"\n")
            with peer.makefile("rb") as frame:
                return json.loads(frame.readline())

    def expire_first():
        for index in range(16, 32):
            job = f"{index:032x}"
            submit(job, "/usr/bin/true")
            cli("wait", job)

    def observation_state():
        return json.loads(cli("incident", "--job", A))["job_survivors"]

    try:
        until((root / "control.sock").is_socket, "fixture did not start")
        submit(A, "/bin/sh", "-c", RETIRE_WORK if mode == "retire" else WORK)
        if mode == "retire":
            until((root / "workload-ready").exists, "fixture workload did not reach its gate")
            until(lambda: b" running " in cli("status", A), "fixture never became active")
            assert request({"Admission": "paused"}) == {"Admission": "paused"}
            refused = request("Retire")
            assert refused.get("Error", "").startswith("service is not idle;"), refused
            assert not workload_gate.exists()
            workload_gate.touch()
            until((root / "control-retirement-entered").exists,
                  "owner did not reach control retirement gate", 8)
            assert cli("wait", A, expected=7) == b"core-output\n"
            settled = json.loads((root / f"{A}.json").read_bytes())
            assert set(settled["phase"]) == {"Exited"}
            control_nonce = bytes(settled["nonce"]).hex()[:10]
            assert (root / f"o-{control_nonce}").is_socket()
            refused = request("Retire")
            assert refused.get("Error", "").startswith("service is not idle;"), refused
            control_gate.touch()
        if mode in ("retained", "expired", "retire"):
            until((root / "observation-entered").exists, "optional writer did not reach gate", 8)
        if mode == "late-reserve":
            until((root / "reservation-entered").exists, "optional reservation did not reach gate", 8)

        assert cli("wait", A, expected=7) == b"core-output\n"
        record = json.loads((root / f"{A}.json").read_bytes())
        nonce = bytes(record["nonce"]).hex()
        leaf = root / f"observation.{A}.{nonce}"
        raw_receipt = root / A / "receipt"
        before = raw_receipt.read_bytes()
        receipt_id, result = json.loads(before)
        assert receipt_id == {"id": A, "nonce": record["nonce"]}
        assert "observed_helpers" not in result["Exited"] and "observed_helpers" not in record
        if mode == "directory":
            until(leaf.is_dir, "optional reserve did not reach the directory collision", 8)
        assert not (root / f"o-{nonce[:10]}").exists()
        assert observation_state() == {"state": "unavailable", "observation": "unknown", "action": "none"}

        if mode == "directory":
            assert leaf.is_dir() and not (root / "observation-entered").exists()
        elif mode == "late-reserve":
            assert not leaf.exists()
            expire_first()
            gate.touch()
            until((root / "discarded-late-reservation").exists, "late reservation was not discarded", 8)
            assert not leaf.exists()
            assert observation_state()["state"] == "diagnostics-not-retained"
        else:
            assert leaf.is_file() and leaf.stat().st_size == 0
            if mode == "expired":
                expire_first()
                assert not leaf.exists(), "real history trim did not unlink held observation"
            if mode == "retire":
                assert request("Retire") == {"Admission": "retiring"}
                assert not gate.exists() and not (root / "observation-returned").exists()
            gate.touch()
            until((root / "observation-returned").exists, "optional write did not return", 8)
            if mode == "expired":
                assert not leaf.exists(), "held-fd write brought back evicted evidence"
                assert observation_state()["state"] == "diagnostics-not-retained"
            else:
                exact, observed = json.loads(leaf.read_bytes())
                assert exact == receipt_id and observed["ids"]
                assert observation_state()["provenance"] == "observed-in-owned-group"
                if mode == "retained":
                    query = subprocess.Popen(
                        [binary, "incident", "--job", A], cwd=root,
                        env=dict(env, WC_PROOF_HOLD_INCIDENT_READ="1"),
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    )
                    until((root / "incident-entered").exists, "incident did not read evidence", 8)
                    expire_first()
                    query_gate.touch()
                    output, error = query.communicate(timeout=8)
                    assert query.returncode == 0 and not error
                    assert json.loads(output)["job_survivors"]["state"] == "diagnostics-not-retained"
        assert raw_receipt.read_bytes() == before
    except BaseException as error:
        original = error
        raise
    finally:
        try:
            cleanup(root, [gate, query_gate, workload_gate, control_gate], clients, daemon, original,
                    command=command)
        finally:
            kill_wait(query)
    print(f"PASS {mode}: exact core receipt settled independently of optional evidence")


def main():
    if sys.platform != "darwin":
        raise SystemExit("helper sidecar fault fixture requires macOS")
    repo = Path(__file__).resolve().parents[2]
    root = Path(tempfile.mkdtemp(dir="/tmp", prefix="chill-obs-"))
    try:
        copy = root / "source"
        copy.mkdir()
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copy2(repo / name, copy)
        shutil.copytree(repo / "src", copy / "src")
        source = copy / "src/execution/helper_observation/sidecar.rs"
        replace_once(source, RESERVE, COLLISION)
        replace_once(source, PUBLISH, BARRIER)
        replace_once(source, PUBLISH_END, OBSERVED_END)
        owner = copy / "src/execution/attempt_owner.rs"
        replace_once(owner, CONTROL_END, CONTROL_BARRIER)
        replace_once(owner, DISCARD, DISCARD_OBSERVED)
        replace_once(copy / "src/pressure_report/survivors.rs", READ_RECHECK, READ_BARRIER)
        binary = build(copy, target=copy / "target")
        for mode in ("directory", "retained", "expired", "late-reserve", "retire"):
            run(binary, root / mode, mode)
    except BaseException:
        print(f"Retained helper sidecar fault fixture at {root}", file=sys.stderr)
        raise
    else:
        shutil.rmtree(root)


if __name__ == "__main__":
    main()
