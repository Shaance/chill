"""Exercise the real LaunchAgent only on an ephemeral GitHub macOS runner."""
import contextlib
import errno
import json
import os
from pathlib import Path
import plistlib
import pwd
import shutil
import signal
import socket
import subprocess as sp
import sys
import tempfile

from admission_pause import ADMISSION_ERROR, FAULT, NO_LISTENER, PERSIST
from launch_windows import build, replace_once
from probe import require, until

LABEL = "dev.shaance.workstation-coordinator"
STATE = "CHILL_STATE_DIR"
PLIST_STATE = "WORKSTATION_COORDINATOR_STATE_DIR"
A, B, C, D, E, F = (letter * 32 for letter in "abcdef")
G = "1" * 32


def launch(*args):
    return sp.run(["/bin/launchctl", *args], capture_output=True, text=True, timeout=15)


def cut_client(repo, scratch):
    source = scratch / "instrumented"
    source.mkdir()
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(repo / name, source)
    shutil.copytree(repo / "src", source / "src")
    replace_once(source / "src/storage.rs", PERSIST, FAULT)
    backend = source / "src/service.rs"
    for edge, anchor in (
        ("before", '        let command = mutate_launchctl('),
        ("after", '        while self.registered()? {'),
        ("assets", '            fs::remove_file(self.plist_path())?;'),
        ("final", '            storage.write_admission(Admission::Paused)?;\n        } else {'),
    ):
        indent = anchor[:len(anchor) - len(anchor.lstrip())]
        next_line = indent + "    "
        hook = (
            f'{indent}if env::var("WC_SERVICE_CUT").is_ok_and(|cut| cut == "{edge}") {{\n'
            f'{next_line}fs::write(self.root.join("fixture-removal-cut"), "{edge}")?;\n'
            f'{next_line}thread::sleep(Duration::from_secs(25));\n'
            f'{next_line}return Err(invalid("fixture removal was not interrupted"));\n'
            f'{indent}}}\n'
        )
        replace_once(backend, anchor, hook + anchor)
    command = r'/bin/launchctl \"$@\" </dev/null; exit $?'
    prefix = (
        'if [ "$1" = bootout ] && [ "${WC_SERVICE_CUT-}" = during ]; then '
        'cd "$CHILL_STATE_DIR" || exit 1; '
        'printf during > fixture-removal-cut; '
        'for n in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do '
        '[ -f finish-bootout ] && break; sleep 1; '
        'done; [ -f finish-bootout ] || exit 1; fi; '
    )
    replace_once(backend, command, prefix.replace('"', r'\"') + command)
    cut_binary = source / "cut-client"
    build(source).rename(cut_binary)
    # Match the escaped line ending in the Rust format string. The golden
    # legacy plist in the Rust test uses a literal newline instead.
    run_at_load = r"<key>RunAtLoad</key><true/>\n"
    replace_once(backend, run_at_load, "<!-- next template --> " + run_at_load)
    return cut_binary, build(source)


def exercise(binary, injected, different_template, root, agents, target):
    env = os.environ | {STATE: str(root)}
    plist = agents / (LABEL + ".plist")
    installed_binary = root / "service-workstation-coordinator"
    staged_guidance = f'"${STATE}/service-workstation-coordinator" service remove'
    mark = root / "fixture-removal-cut"
    gate = root / "gate"
    finishing = root / "finish-bootout"
    owner_pid = None
    owner_key = None

    def cli(*args, exe=binary, scope=root, **options):
        return sp.run([exe, *args], cwd=scope, env=env | {STATE: str(scope)}, capture_output=True,
                      text=True, timeout=15, **options)

    def success(*args, out="", exe=binary):
        result = cli(*args, exe=exe)
        require(result.returncode == 0 and out in result.stdout, result)
        return result

    def fails(*args, err="", exe=binary):
        result = cli(*args, exe=exe)
        require(result.returncode != 0 and err in result.stderr, result)
        return result

    def mode(text):
        return success("service", "status", out=text)

    def wire_admission(wanted):
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(3)
            client.connect(str(root / "control.sock"))
            client.sendall(json.dumps({"Admission": wanted}).encode() + b"\n")
            return json.loads(client.makefile("rb").readline())

    def legacy_resume():
        reply = wire_admission("open")
        require("only managed service resume" in reply.get("Error", ""), reply)

    def pid():
        listing = launch("list")
        row = [line.split() for line in listing.stdout.splitlines()
               if line.split()[-1:] == [LABEL]]
        require(listing.returncode == 0 and len(row) == 1 and len(row[0]) == 3,
                "GUI job is not visible in this caller's documented launchctl list")
        return row[0][0]

    def interrupt(edge):
        mark.unlink(missing_ok=True)
        with sp.Popen([injected, "service", "remove"], cwd=root,
                      env=env | {"WC_SERVICE_CUT": edge},
                      stdout=sp.PIPE, stderr=sp.PIPE) as child:
            try:
                until(lambda: mark.exists() and mark.read_text() == edge,
                      f"remove did not reach {edge} bootout cut")
                if edge == "final":
                    fails("serve", err="already owns this state directory")
                else:
                    fails("service", "resume", err="lifecycle operation is in progress")
                if edge in ("before", "during"):
                    legacy_resume()
                child.kill()
                require(child.wait(timeout=5) == -signal.SIGKILL, "remove client survived")
                if edge == "during":
                    fails("service", "resume", err="lifecycle operation is in progress")
                    legacy_resume()
                    finishing.touch()
                    until(lambda: launch("print", target).returncode == 113,
                          "bootout did not finish after its caller died")
                    until(lambda: cli("service", "status").returncode == 0,
                          "service state unreadable after interrupted bootout")
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5)

    try:
        agents.mkdir(parents=True, exist_ok=True)
        with plist.open("xb") as out:
            out.write(b"foreign fixture plist\n")
        fails("service", "install", err="foreign or modified LaunchAgent plist")
        require(plist.read_bytes() == b"foreign fixture plist\n", "installer overwrote foreign file")
        plist.unlink()

        failed = root / "failed-start"
        failed.mkdir(mode=0o700)
        disabled = launch("disable", target)
        require(disabled.returncode == 0, disabled)
        try:
            failed_start = cli("service", "install", scope=failed)
            require(failed_start.returncode != 0 and plist.exists()
                    and (failed / installed_binary.name).exists(), failed_start)
            cleaned = cli("service", "remove", scope=failed)
            require(cleaned.returncode == 0 and "installed=false loaded=false" in cleaned.stdout, cleaned)
            require(not plist.exists() and not (failed / installed_binary.name).exists()
                    and json.loads((failed / "admission").read_text()) == "paused",
                    "failed bootstrap did not yield removable assets and reusable state")
        finally:
            enabled = launch("enable", target)
            require(enabled.returncode == 0, enabled)
        print("PASS disabled first start could be removed into durable Paused", flush=True)

        with sp.Popen([binary, "serve"], cwd=root, env=env,
                      stdout=sp.DEVNULL, stderr=sp.DEVNULL) as foreground:
            try:
                until(lambda: cli("status").returncode == 0, "foreground did not start")
                fails("service", "install", err="already owns this state directory")
                require(not plist.exists() and not installed_binary.exists(),
                        "installer changed assets while a foreground daemon owned the root")
            finally:
                foreground.terminate()
                foreground.wait(timeout=5)

        success("service", "install", out="installed=true loaded=true reachable=true admission=open")
        require(installed_binary.read_bytes() == binary.read_bytes(), "wrong installed binary")
        with plist.open("rb") as f:
            payload = plistlib.load(f)
        require(payload["Label"] == LABEL and payload["ProgramArguments"] == [str(installed_binary), "serve"]
                and payload["EnvironmentVariables"] == {PLIST_STATE: str(root)}, payload)
        require(launch("print", target).returncode == 0, "LaunchAgent not actually loaded")
        require(pid().isdigit(), "installed LaunchAgent has no PID")
        success("service", "install", out="admission=open")
        fails("service", "remove", err="pause the service")
        require("Error" in wire_admission("retiring"), "admission API bypassed the retirement gate")
        mode("admission=open")

        other = root / "other"
        other.mkdir(mode=0o700)
        result = cli("service", "remove", scope=other)
        require(result.returncode != 0 and plist.exists(), "another state root removed our service")

        with sp.Popen([binary, "serve"], cwd=other, env=env | {STATE: str(other)},
                      stdout=sp.DEVNULL, stderr=sp.DEVNULL) as foreground:
            try:
                def check_other(action, wanted):
                    result = cli("service", action, scope=other)
                    return (result.returncode, result.stdout, result.stderr) == (
                        0, f"admission={wanted}\n", "")

                until(lambda: check_other("status", "open"), "separate foreground daemon did not start")
                require(check_other("pause", "paused"), "managed plist blocked foreground pause")
                require(check_other("status", "paused"), "managed plist blocked foreground readback")
                mode("installed=true loaded=true reachable=true admission=open")
                require(check_other("resume", "open"), "managed plist blocked foreground resume")
            finally:
                foreground.terminate()
                foreground.wait(timeout=5)

        workload = ("python3", "-c", "import os,pathlib,sys,time; "
                    "pathlib.Path('fixture-owner').write_text(str(os.getsid(0))); "
                    "deadline=time.monotonic()+30; "
                    "\nwhile not pathlib.Path('gate').exists() and time.monotonic()<deadline: time.sleep(.02)"
                    "\nassert pathlib.Path('gate').exists(); print('A drained'); "
                    "print('A diagnostic', file=sys.stderr)")
        success("submit", "--key", A, "--", *workload)
        observed = root / "fixture-owner"
        until(lambda: observed.exists() and observed.read_text().isdigit()
              and "running pid=" in cli("status", A).stdout, "A did not start")
        owner_key = A
        owner_pid = int((root / "fixture-owner").read_text())
        require(owner_pid != os.getpid() and os.getsid(owner_pid) == owner_pid,
                "fixture is not the owner session")
        success("submit", "--key", B, "--", "/bin/echo", "B drained")
        success("status", B, out="queued")
        success("service", "pause", out="admission=paused")
        fails("run", "--key", C, "--", "/usr/bin/true", err="paused")
        fails("service", "remove", err="not idle")
        os.kill(owner_pid, signal.SIGSTOP)
        try:
            until(lambda: "cannot_verify" in cli("status", A).stdout, "stopped owner did not become unverifiable")
            fails("service", "remove", err="not idle")
        finally:
            os.kill(owner_pid, signal.SIGCONT)
        gate.touch()
        # SIGCONT resumes the worker immediately, but the scheduler must
        # observe the recovery before wait can replay its exact receipt.
        until(lambda: "exited code=0" in cli("status", A).stdout,
              "the scheduler did not observe the resumed owner's terminal result")
        first = success("wait", A, out="A drained")
        require((first.stdout, first.stderr) == ("A drained\n", "A diagnostic\n"),
                "pause changed an accepted result's output streams")
        success("run", "--key", B, "--", "/bin/echo", "B drained", out="B drained")
        owner_pid = None
        print("PASS actual install, foreign and foreground refusal, pause/drain and refusal while active", flush=True)

        before = pid()
        restarted = launch("kickstart", "-k", target)
        require(restarted.returncode == 0, restarted)
        until(lambda: pid().isdigit() and pid() != before
              and "reachable=true admission=paused" in cli("service", "status").stdout,
              "the new LaunchAgent PID did not recover Paused after kickstart")
        success("wait", B, out="B drained")

        # The owner can briefly finish after the CLI receives the result.
        until(lambda: not list(root.glob("o-*")), "settled owner sockets still present")
        interrupt("before")
        mode("installed=true loaded=true reachable=true admission=retiring")
        fails("run", "--key", C, "--", "/usr/bin/true", err="retiring")
        success("service", "resume", out="admission=open")

        gate.unlink()
        (root / "fixture-owner").unlink()
        success("submit", "--key", D, "--", *workload)
        until(lambda: observed.exists() and observed.read_text().isdigit()
              and "running pid=" in cli("status", D).stdout, "D did not start")
        owner_key = D
        owner_pid = int((root / "fixture-owner").read_text())
        require(owner_pid != os.getpid() and os.getsid(owner_pid) == owner_pid,
                "fixture is not the owner session")
        success("service", "pause", out="admission=paused")
        os.kill(owner_pid, signal.SIGSTOP)
        try:
            until(lambda: " release " in cli("status", D).stdout,
                  "stopped owner did not produce a release offer")
            offer = cli("status", D).stdout.split(" release ", 1)[1].split()[1]
            success("release", D, offer, out="launch-unknown")
            fails("service", "remove", err="not idle")
            before = pid()
            restarted = launch("kickstart", "-k", target)
            require(restarted.returncode == 0, restarted)
            until(lambda: pid().isdigit() and pid() != before
                  and "reachable=true admission=paused" in cli("service", "status").stdout,
                  "new service PID did not recover with the released owner still stopped")
            fails("service", "remove", err="unresolved execution owner")
        finally:
            os.kill(owner_pid, signal.SIGCONT)
        gate.touch()
        until(lambda: "exited" in cli("status", D).stdout, "released owner's exact receipt was not adopted")
        success("wait", D, out="A drained")
        owner_pid = None

        until(lambda: not list(root.glob("o-*")), "settled owner sockets still present")
        interrupt("during")
        mode("installed=true loaded=false reachable=false admission=unconfirmed")
        until(lambda: cli("service", "resume").returncode == 0,
              "locked bootout did not release its lifecycle operation")
        success("service", "pause", out="admission=paused")
        interrupt("after")
        mode("installed=true loaded=false reachable=false admission=unconfirmed")
        require(plist.exists() and installed_binary.exists(), "interrupted bootout removed installation")
        success("service", "resume", out="installed=true loaded=true reachable=true admission=open")
        success("run", "--key", C, "--", "/bin/echo", "C after resume", out="C after resume")
        success("service", "pause", out="admission=paused")
        until(lambda: not list(root.glob("o-*")), "settled owner sockets still present")
        interrupt("assets")
        require(plist.exists() and not installed_binary.exists(),
                "interruption did not leave the expected recoverable plist")
        # Ask launchd to start a controlled program that exits normally under
        # this exact plist. Then remove the executable to test the dormant path.
        installed_binary.write_text(f'#!/bin/sh\n: > "${PLIST_STATE}/dormant-started"\n')
        installed_binary.chmod(0o700)
        dormant = launch("bootstrap", target.rsplit("/", 1)[0], str(plist))
        require(dormant.returncode == 0, dormant)
        until(lambda: (root / "dormant-started").is_file() and pid() == "-",
              "expected a genuine registered label with no running process")
        installed_binary.unlink()
        success("service", "remove", out="installed=false loaded=false reachable=false")
        require(json.loads((root / "admission").read_text()) == "paused",
                "dormant removal did not restore Paused")

        success("service", "install", out="installed=true loaded=true reachable=true admission=paused")
        backup = Path(tempfile.mkdtemp(prefix="previous-", dir=root.parent))
        previous = backup / "chill"
        shutil.copy2(installed_binary, previous)
        before = plist.read_bytes(), plist.stat().st_ino
        interrupt("assets")
        require((plist.read_bytes(), plist.stat().st_ino) == before
                and not installed_binary.exists()
                and launch("print", target).returncode == 113
                and json.loads((root / "admission").read_text()) == "retiring",
                "interruption did not leave the old plist and durable Retiring")

        refused = cli("service", "remove", exe=different_template)
        require(refused.returncode == 125
                and "foreign or modified LaunchAgent plist" in refused.stderr
                and STATE in refused.stderr and "original state directory" in refused.stderr
                and "retained trusted executable" in refused.stderr
                and staged_guidance not in refused.stderr, refused)
        require((plist.read_bytes(), plist.stat().st_ino) == before
                and not installed_binary.exists()
                and launch("print", target).returncode == 113
                and json.loads((root / "admission").read_text()) == "retiring",
                "the newer CLI changed the interrupted installation")
        success("service", "remove", exe=previous, out="installed=false loaded=false reachable=false")
        require(not plist.exists() and not installed_binary.exists()
                and json.loads((root / "admission").read_text()) == "paused",
                "the retained previous CLI did not finish removal")

        success("service", "install", exe=different_template, out="reachable=true admission=paused")
        upgraded = success("wait", A, exe=different_template, out="A drained")
        require((upgraded.stdout, upgraded.stderr) == (first.stdout, first.stderr),
                "the interrupted upgrade changed a retained result")
        submission = ("--key", G, "--", "/bin/echo", "G after upgrade")
        fails("submit", *submission, exe=different_template, err="paused")
        require(not (root / f"{G}.json").exists(), "the paused upgrade spent a fresh key")
        success("service", "resume", exe=different_template, out="reachable=true admission=open")
        success("run", *submission, exe=different_template, out="G after upgrade")
        success("service", "pause", exe=different_template, out="admission=paused")
        until(lambda: not list(root.glob("o-*")), "settled upgraded owner socket still present")
        success("service", "remove", exe=different_template, out="installed=false loaded=false reachable=false")
        print("PASS interrupted upgrade: mismatched CLI refused, old CLI finished removal, new CLI reopened",
              flush=True)

        success("service", "install", out="installed=true loaded=true reachable=true admission=paused")
        interrupt("final")
        require(not plist.exists() and not installed_binary.exists()
                and json.loads((root / "admission").read_text()) == "retiring",
                "final interruption did not leave durable retirement")
        success("service", "remove", out="installed=false loaded=false reachable=false")
        success("service", "remove", out="installed=false loaded=false reachable=false")

        success("service", "install", out="installed=true loaded=true reachable=true admission=paused")
        before = plist.read_bytes(), plist.stat().st_ino, pid()
        for executable, scope in ((different_template, root), (installed_binary, other)):
            refused = cli("service", "remove", exe=executable, scope=scope)
            require(refused.returncode == 125
                    and "foreign or modified LaunchAgent plist" in refused.stderr
                    and "retained trusted executable" in refused.stderr
                    and (staged_guidance in refused.stderr) == (scope == root), refused)
            require((plist.read_bytes(), plist.stat().st_ino, pid()) == before
                    and installed_binary.read_bytes() == binary.read_bytes(),
                    "a mismatched template or state root changed the installation")
        removed = cli("service", "remove", exe=installed_binary)
        require(removed.returncode == 0 and "installed=false loaded=false reachable=false" in removed.stdout,
                removed)
        print("PASS different template and wrong root refused, installed copy removed matching plist", flush=True)
        require(launch("print", target).returncode == 113 and not plist.exists()
                and not installed_binary.exists(), "one managed installation artifact remains")
        status = cli("service", "status")
        endpoint = root / "control.sock"
        require(status.returncode == 125 and status.stdout == "" and status.stderr in {
            f'{ADMISSION_ERROR}{NO_LISTENER} "{endpoint}": {os.strerror(code)} (os error {code})\n'
            for code in (errno.ENOENT, errno.ECONNREFUSED)
        }, status)
        require(all((root / f"{key}.json").is_file() for key in (A, B, C, D))
                and (root / f"{B}.out").read_text() == "B drained\n", "removal destroyed real history")
        with sp.Popen([binary, "serve"], cwd=root, env=env,
                      stdout=sp.DEVNULL, stderr=sp.DEVNULL) as foreground:
            try:
                until(lambda: cli("service", "status").stdout == "admission=paused\n",
                      "foreground did not reopen preserved state in Paused")
                repeated = success("wait", A, out="A drained")
                require((repeated.stdout, repeated.stderr) == (first.stdout, first.stderr),
                        "removal changed retained results")
                fails("run", "--key", E, "--", "/bin/echo", "E after removal", err="paused")
                success("service", "resume", out="admission=open")
                success("run", "--key", E, "--", "/bin/echo", "E after removal", out="E after removal")
            finally:
                foreground.terminate()
                foreground.wait(timeout=5)
        print("PASS restart, race-safe interrupted removal/resume, actual bootout and retained history", flush=True)

        # Install the fixture daemon with the admission-write fault seam.
        installed = cli("service", "install", exe=injected)
        require(installed.returncode == 0 and "reachable=true admission=open" in installed.stdout, installed)
        before = pid()
        fault = root / "admission.fault"
        admission = root / "admission"

        def after_rename(action, visible, *, keep_fault=False):
            fault.write_text("after")
            result = fails("service", action, err="injected admission failure after rename")
            require(result.returncode == 125 and not result.stdout, result)
            if not keep_fault:
                fault.unlink()
            require(json.loads(admission.read_text()) == visible and pid() == before,
                    "fault did not leave the expected visible mode in the same service")
            marker = admission.stat()
            mode("installed=true loaded=true reachable=true admission=unconfirmed")
            after_status = admission.stat()
            require((marker.st_ino, marker.st_mtime_ns) == (after_status.st_ino, after_status.st_mtime_ns),
                    "ordinary status rewrote unconfirmed admission")
            fails("submit", "--key", F, "--", "/bin/echo", "F after recovery", err="unconfirmed")
            require(not (root / f"{F}.json").exists(), "failed admission let a fresh key through")

        after_rename("pause", "paused")
        success("service", "resume", out="reachable=true admission=open")
        require(pid() == before, "ordinary unconfirmed pause was recovered by replacing the service")
        print("PASS unconfirmed Paused reopened in the same authenticated service", flush=True)

        success("service", "pause", out="admission=paused")
        after_rename("remove", "retiring", keep_fault=True)
        fails("service", "resume", err="injected admission failure after rename")
        mode("installed=true loaded=true reachable=true admission=unconfirmed")
        require(pid() == before, "persistent sync failure booted out the retiring service")
        print("PASS managed resume refused bootout while Retiring could not be confirmed", flush=True)

        fault.unlink()
        # The first mutating request after the fault clears must be managed resume.
        # A raw Open now could confirm Retiring before the path we want to test.
        success("service", "resume", out="installed=true loaded=true reachable=true admission=open")
        require(pid().isdigit() and pid() != before, "managed recovery did not replace the retiring PID")
        recovered = success("wait", A, out="A drained")
        require((recovered.stdout, recovered.stderr) == (first.stdout, first.stderr),
                "managed resume changed retained results")
        success("run", "--key", F, "--", "/bin/echo", "F after recovery", out="F after recovery")
        success("service", "pause", out="admission=paused")
        until(lambda: not list(root.glob("o-*")), "settled owner sockets still present")
        success("service", "remove", out="installed=false loaded=false reachable=false")
        print("PASS managed resume recovered visible Retiring and preserved old output", flush=True)
    finally:
        gate.touch(exist_ok=True)
        finishing.touch(exist_ok=True)
        if owner_pid:
            with contextlib.suppress(ProcessLookupError):
                os.kill(owner_pid, signal.SIGCONT)
            cli("wait", owner_key)
        if launch("print", target).returncode == 0:
            launch("bootout", target)
        if plist.is_file():
            contents = plist.read_bytes()
            if contents == b"foreign fixture plist\n" or str(root).encode() in contents:
                plist.unlink()


if __name__ == "__main__":
    require(sys.platform == "darwin" and os.environ.get("GITHUB_ACTIONS") == "true"
            and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted",
            "this test requires a disposable hosted macOS GUI runner")
    uid = os.geteuid()
    domain = f"gui/{uid}"
    target = f"{domain}/{LABEL}"
    agents = Path(pwd.getpwuid(uid).pw_dir) / "Library/LaunchAgents"
    require(launch("print", domain).returncode == 0, "hosted runner lacks a GUI bootstrap domain")
    absent = launch("print", target)
    require(absent.returncode == 113 and not (agents / (LABEL + ".plist")).exists(),
            f"refusing a preexisting service or unknown launchctl absence encoding: {absent}")
    stock = Path(sys.argv[1]).resolve(strict=True)
    repo = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(prefix="wc8-launchd-", dir="/private/tmp") as temp:
        scratch = Path(temp)
        fixture_stock = scratch / "stock"
        shutil.copy2(stock, fixture_stock)
        injected, different_template = cut_client(repo, scratch)
        state = scratch / "state & stage"
        state.mkdir(mode=0o700)
        exercise(fixture_stock, injected, different_template, state, agents, target)
    print("PASS actual hosted GUI-domain lifecycle; fresh login was not exercised", flush=True)
