"""Exercise handoff and receipt boundaries in a disposable daemon, using stock clients."""

import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from probe import check_start_marker, kill_wait, require, until


A, B, UNKNOWN = (f"{num:032x}" for num in range(1, 4))
PROBE = [sys.executable, str(Path(__file__).with_name("probe.py").resolve())]
OVERLAP = "fresh B started beside A after the post-GO owner loss; B observed overlap"
EOF_AS_GO = "pre-GO EOF receipt did not bind the original grant"
EXPECTED_RESULT = (7, "build output\n", "build diagnostic\n")


def replace_once(path, original, replacement):
    code = path.read_text()
    require(code.count(original) == 1, f"{path.name}: expected exactly one fault boundary")
    path.write_text(code.replace(original, replacement))


def instrument(repo, copy):
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(repo / name, copy)
    shutil.copytree(repo / "src", copy / "src")
    # A pause in the scheduler leaves the owner and SUBMIT reply worker live.
    replace_once(
        copy / "src/scheduler.rs",
        "let startup = ready.go().ok();",
        """let proof_cut = std::env::var("WC_PROOF_CUT").ok();
                let pause_at = |edge: &str| {
                    if proof_cut.as_deref() == Some(edge) {
                        std::fs::write(self.storage.root().join("handoff.cut"), edge)
                            .expect("signal fixture cut");
                        std::thread::sleep(std::time::Duration::from_secs(15));
                        std::process::exit(82);
                    }
                };
                pause_at("before-go");
                let startup = ready.go().ok();
                pause_at("after-go");""",
    )
    replace_once(
        copy / "src/server.rs",
        "    send_frame(&mut stream, &response.reply)?;",
        """    if response.output.is_some()
        && std::env::var("WC_PROOF_CUT").is_ok_and(|cut| cut == "lost-result")
    {
        std::process::exit(83);
    }
    send_frame(&mut stream, &response.reply)?;""",
    )
    replace_once(
        copy / "src/storage.rs",
        "    temp.persist(path)?;",
        """    if path.ends_with("receipt") && Path::new("delay-receipt").exists() {
        fs::write("receipt-delayed", b"")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !Path::new("allow-receipt").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    temp.persist(path)?;""",
    )


def build(copy, *, target=None):
    if target is None:
        target = os.environ.get("WC_PROOF_TARGET_DIR", copy / "target")
    target = Path(target).resolve()
    subprocess.run(
        ["cargo", "build", "--locked", "--offline", "--jobs", "2", "--target-dir", str(target)],
        cwd=copy,
        check=True,
    )
    binary = copy / "chill"
    shutil.copy2(target / "debug/chill", binary)
    return binary


def drill(client, injected, cut, root, replay, dropped_fence=False):
    root.mkdir(mode=0o700)
    env = {"CHILL_STATE_DIR": str(root)}
    daemon = None
    starts = root / "a.starts"
    boundary = root / "handoff.cut"
    release = root / "release"
    record = root / f"{A}.json"
    competing = ("--key", B, "--", *PROBE, "observe", str(root), "b.started")
    recovering_result = cut == "lost-result"
    before_go = cut == "before-go"
    receipt = root / A / "receipt"
    workload = (
        ("/bin/sh", "-c", "echo start >> a.starts; echo 'build output'; "
         "echo 'build diagnostic' >&2; exit 7")
        if recovering_result else
        ("/bin/sh", "-c", "echo start >> a.starts") if before_go else
        (*PROBE, "hold", str(root))
    )
    same_key = ("--key", A, "--", *workload)

    def cli(*args):
        return subprocess.run(
            [client, *args], cwd=root, env=env, capture_output=True, text=True, timeout=5,
        )

    def check(*args, code=0, stdout=None, error=""):
        result = cli(*args)
        require(result.returncode == code and (stdout is None or result.stdout == stdout)
                and error in result.stderr, f"{args[0]}: unexpected result {result}")
        return result

    def start(binary, fault=""):
        nonlocal daemon
        daemon = subprocess.Popen([binary, "serve"], cwd=root, env={**env, "WC_PROOF_CUT": fault})

        def ready():
            require(daemon.poll() is None, "fixture daemon exited before readiness")
            return "unknown job ID" in cli("status", UNKNOWN).stderr

        until(ready, "fixture daemon did not become ready")

    def refuse_competitor():
        result = cli("submit", *competing)
        if result.returncode == 0:
            check("wait", B)
            observation = (root / "b.started").read_text()
            raise RuntimeError(f"fresh B started beside A after the post-GO owner loss; B observed {observation}"
                               if cut == "after-go" else f"B started after {cut}: {observation}")
        require(result.returncode == 125 and f"slot blocked by launch-unknown job {A}" in result.stderr,
                f"B did not observe the unresolved grant: {result}")
        require(not (root / f"{B}.json").exists() and not (root / "b.started").exists(),
                "B left a record or reached its workload despite refusal")

    def release_orphan():
        release.touch(exist_ok=True)
        pid = int((root / "a.pid").read_text())

        def exited():
            try:
                os.killpg(pid, 0)
            except ProcessLookupError:
                return True
            except PermissionError:
                # Darwin can report EPERM while the last member is a zombie.
                return False
            return False

        until(exited, "fixture A process group did not exit")

    try:
        start(injected, cut)
        check("submit", *same_key, stdout=f"{A}\n")
        if recovering_result:
            check("wait", A, code=125, stdout="", error="incomplete or oversized control message")
            require(daemon.wait(timeout=4) == 83, "daemon missed the lost-result cut")
        else:
            until(lambda: boundary.exists() and boundary.stat().st_size > 0,
                  "scheduler handoff cut not reached")
            require(boundary.read_text() == cut, "wrong handoff cut")
            if not before_go:
                until((root / "a.lock-ready").exists, "spawned A did not acquire its lock")
                owner, session = map(int, (root / "a.owner").read_text().split())
                pid = int((root / "a.pid").read_text())
                require(owner == session and owner != daemon.pid and os.getpgid(pid) == pid,
                        "fixture did not prove its exact owner and private process group")
                # The fixture workload is still holding its gate and reports this
                # session leader as its direct parent. Killing it removes the receipt source.
                os.kill(owner, signal.SIGKILL)
            kill_wait(daemon)
            require(daemon.returncode == -signal.SIGKILL, "fixture scheduler did not die at the cut")

        durable = json.loads(record.read_text())
        audit = durable["audit"]
        require(audit["granted_ms"] is not None, "cut did not follow a durable grant")
        if not recovering_result:
            require(durable["phase"] == "Granted" and len(durable["nonce"]) == 16
                    and audit["started_ms"] is None and audit["finished_ms"] is None,
                    "handoff cut did not leave an exact bare grant")
        if before_go:
            until(receipt.exists, "owner did not certify pre-GO EOF")
            identity, result = json.loads(receipt.read_text())
            require(identity == {"id": A, "nonce": durable["nonce"]} and result == "NotLaunched",
                    EOF_AS_GO)
        if recovering_result:
            require(durable["phase"]["Exited"]["outcome"] == {"Exit": 7}
                    and audit["started_ms"] is not None and audit["finished_ms"] is not None,
                    "result reply was lost without a committed outcome")
        start(replay)
        expected_status = ("exited code=7" if recovering_result else
                           "abandoned" if before_go else
                           "launch-unknown" if dropped_fence else "cannot_verify (slot blocked)")
        require(check("status", A).stdout.startswith(f"{A} {expected_status} "), "wrong replay status")
        replayed = json.loads(record.read_text())
        if before_go:
            require(replayed["phase"] == "Abandoned" and replayed["nonce"] == durable["nonce"],
                    "restart did not accept the exact NotLaunched receipt")
        else:
            require(replayed == durable, "restart rewrote A's record")
        for _ in range(3):
            check("submit", *same_key, stdout=f"{A}\n")
            if recovering_result:
                result = cli("run", *same_key)
                require((result.returncode, result.stdout, result.stderr) == EXPECTED_RESULT, result)
            else:
                check("run", *same_key, code=125, stdout="",
                      error=f"job {A}: {'abandoned' if before_go else 'launch-unknown' if dropped_fence else 'cannot_verify'}")
        require(json.loads(record.read_text()) == replayed, "same-key retry rewrote A's record")

        if before_go or recovering_result:
            check("run", "--key", B, "--", "/bin/echo", "next build", stdout="next build\n")
        else:
            require(not receipt.exists(), "post-GO owner loss unexpectedly left a receipt")
            refuse_competitor()
            release_orphan()
            require((root / "a.finished").exists(), "orphan A did not finish normally")
            refuse_competitor()
        count = starts.read_text().splitlines() if starts.exists() else []
        expected = [] if before_go else ["start"]
        require(count == expected, f"{cut}: expected {expected}, observed {count}")
        print(f"PASS {cut}: {len(count)} A launches, {expected_status}, three same-key retry pairs"
              + ("; exact NotLaunched receipt accepted; B returned normally" if before_go else
                 "; result streams and code replayed; B returned normally" if recovering_result else
                 "; B refused while orphan A lived and after it finished"), flush=True)
    finally:
        kill_wait(daemon)
        if cut == "after-go" and (root / "a.pid").exists():
            release_orphan()


def slow_receipt(client, injected, root):
    root.mkdir(mode=0o700)
    options = dict(cwd=root, env={"CHILL_STATE_DIR": str(root)})
    (root / "delay-receipt").touch()
    daemon = subprocess.Popen([injected, "serve"], **options)
    waiter = None
    try:
        def cli(*args):
            return subprocess.run([client, *args], **options, capture_output=True, text=True, timeout=4)

        until(lambda: "unknown job ID" in cli("status", UNKNOWN).stderr, "slow-receipt daemon did not listen")
        submitted = cli("submit", "--key", A, "--", "/bin/sh", "-c",
                        "printf 'build output\n'; printf 'build diagnostic\n' >&2; exit 7")
        require(submitted.returncode == 0 and submitted.stdout == f"{A}\n", submitted)
        waiter = subprocess.Popen([client, "wait", A], **options, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True)
        until((root / "receipt-delayed").exists, "owner did not reach its actual receipt write")
        # Hold publication across multiple short owner-control deadlines.
        time.sleep(0.65)
        if waiter.poll() is not None:
            raise RuntimeError(f"ordinary wait ended during receipt write: {waiter.communicate()}")
        status = cli("status", A)
        require(status.returncode == 0 and status.stdout.startswith(f"{A} saving-result ")
                and "chill release" not in status.stdout, status)
        require(not (root / A / "receipt").exists(), "fixture had already published the receipt")
        successor = cli("submit", "--key", B, "--", "/bin/sh", "-c", "touch b.started; echo next")
        require(successor.returncode == 0, successor)
        recent = cli("status", "--recent")
        require(recent.returncode == 0 and not recent.stderr
                and recent.stdout.startswith(f"{A} saving-result ")
                and f"{B} queued reason=slot-occupied" in recent.stdout, recent)
        require(not (root / "b.started").exists(), "successor started without durable result")
        (root / "allow-receipt").touch()
        out, err = waiter.communicate(timeout=5)
        require((waiter.returncode, out, err) == EXPECTED_RESULT, (waiter.returncode, out, err))
        next_result = cli("wait", B)
        require(next_result.returncode == 0 and next_result.stdout == "next\n" and not next_result.stderr,
                next_result)
        print("PASS slow receipt: saving-result held the queue, wait returned exact streams and exit 7, successor ran",
              flush=True)
    finally:
        (root / "allow-receipt").touch()
        kill_wait(waiter)
        kill_wait(daemon)


def main(client):
    repo = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="wc-windows-") as scratch:
        root = Path(scratch)
        copy = root / "source"
        copy.mkdir()
        instrument(repo, copy)
        injected = build(copy)
        check_start_marker(root / "marker-control")
        for cut in ("before-go", "after-go", "lost-result"):
            drill(client, injected, cut, root / cut, client)
        slow_receipt(client, injected, root / "slow-receipt")

        # Reuse the existing mutation that clears the replay fence.
        patch = repo / "design/code-proof/drop-replay-fence.patch"
        subprocess.run(["git", "apply", str(patch)], cwd=copy, check=True)
        mutant = build(copy)
        try:
            drill(client, mutant, "after-go", root / "mutant", mutant, dropped_fence=True)
        except RuntimeError as error:
            require(str(error) == OVERLAP, f"replay mutant failed for the wrong reason: {error}")
            print(f"PASS replay mutant detected: {error}", flush=True)
        else:
            raise RuntimeError("post-GO owner-loss drill accepted the replay mutant")
        subprocess.run(["git", "apply", "-R", str(patch)], cwd=copy, check=True)
        replace_once(
            copy / "src/execution/attempt_owner.rs",
            "    handoff.get_mut().read_exact(&mut byte)?;",
            "    if handoff.get_mut().read_exact(&mut byte).is_err() { return Ok(()); }",
        )
        mutant = build(copy)
        eof_root = root / "eof-mutant"
        try:
            drill(client, mutant, "before-go", eof_root, client)
        except RuntimeError as error:
            require(str(error) == EOF_AS_GO, f"EOF mutant failed for the wrong reason: {error}")
            require((eof_root / "a.starts").read_text() == "start\n",
                    "EOF mutant did not start the fixture workload")
            print("PASS EOF-as-GO mutant detected: workload started without GO", flush=True)
        else:
            raise RuntimeError("pre-GO drill accepted the EOF-as-GO mutant")
    require(not root.exists(), "fixture directory was left behind")
    print("PASS fixture daemons stopped, orphan process groups exited, scratch removed", flush=True)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit(f"usage: {sys.argv[0]} PATH_TO_STOCK_CHILL")
    main(Path(sys.argv[1]).resolve(strict=True))
