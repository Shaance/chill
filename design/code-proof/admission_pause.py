"""Exercise admission cut points and the fresh-submission guard in the real CLI."""

from contextlib import contextmanager
import errno
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile

from launch_windows import build, replace_once
from probe import kill_wait, require, until

A, B, C, D = (letter * 32 for letter in "abcd")
DENIED = "service admission is paused; no request was accepted"
IGNORED = "fresh request was accepted while admission was paused"
ADMISSION_ERROR = "chill: service admission could not be confirmed: "
NO_LISTENER = "no Chill service listener accepted the connection at"
HOLD = ("/bin/sh", "-c", "touch a-started; i=0; "
        "while [ ! -e release ] && [ $i -lt 160 ]; do i=$((i+1)); /bin/sleep .05; done; "
        "printf first; printf diagnostic >&2; exit 7")
NEXT = ("/bin/sh", "-c", "touch next-started; printf next")
PERSIST = "    temp.persist(path)?;\n    directory.sync_all()"
ENQUEUE = '''    scheduler
        .send((request, uid, caller, classified, reply))
        .map_err(io::Error::other)?;'''
FAULT = '''    let fault = if path.ends_with("admission") {
        fs::read_to_string(path.with_extension("fault")).unwrap_or_default()
    } else {
        String::new()
    };
    if fault == "before" {
        return Err(io::Error::other("injected admission failure before rename"));
    }
    temp.persist(path)?;
    if fault == "after" {
        return Err(io::Error::other("injected admission failure after rename"));
    }
    if fault == "gate" {
        fs::write("admission-cut", b"")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !Path::new("commit-admission").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    directory.sync_all()'''


@contextmanager
def fixture(client, server, root):
    root.mkdir(mode=0o700)
    options = dict(cwd=root, env={"CHILL_STATE_DIR": str(root)})
    daemon = None

    def cli(*args, code=0, out=None, err="", stderr=None):
        result = subprocess.run([client, *args], **options, capture_output=True, text=True, timeout=5)
        require(result.returncode == code and (out is None or result.stdout == out)
                and err in result.stderr and (stderr is None or result.stderr == stderr), result)
        return result.stdout

    def start():
        nonlocal daemon
        daemon = subprocess.Popen([server, "serve"], **options)
        until(lambda: subprocess.run([client, "service", "status"], **options,
              capture_output=True, timeout=2).returncode == 0, "scheduler did not start")

    def stop():
        nonlocal daemon
        kill_wait(daemon)
        daemon = None

    def begin(*args):
        return subprocess.Popen([client, *args], **options, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True)

    try:
        yield cli, start, stop, begin
    finally:
        (root / "release").touch()
        (root / "commit-admission").touch()
        stop()


def mode(cli, action, value):
    cli("service", action, out=f"admission={value}\n")


def denied(cli, root, error=DENIED):
    # Keep the durable record as an independent witness if the guard is removed.
    expected = IGNORED if error == DENIED else "fresh request was accepted with unconfirmed admission"
    try:
        cli("submit", "--key", C, "--", *NEXT, code=125, out="", err=error)
    except RuntimeError:
        require(not (root / f"{C}.json").exists(), expected)
        raise
    cli("status", C, code=125, out="", err="unknown job ID")
    require(not (root / f"{C}.json").exists() and not (root / "next-started").exists(), expected)


def confirmed_state(binary, root):
    with fixture(binary, binary, root) as (cli, start, stop, begin):
        endpoint = root / "control.sock"
        missing = f"{os.strerror(errno.ENOENT)} (os error {errno.ENOENT})\n"
        refused = f"{os.strerror(errno.ECONNREFUSED)} (os error {errno.ECONNREFUSED})\n"
        diagnostic = f'{ADMISSION_ERROR}{NO_LISTENER} "{endpoint}": '
        cli("service", "status", code=125, out="", stderr=diagnostic + missing)
        for action in ("pause", "resume"):
            cli("service", action, code=125, out="", stderr=ADMISSION_ERROR + missing)

        with socket.socket(socket.AF_UNIX) as listener:
            listener.settimeout(2)
            listener.bind(str(endpoint))
            listener.listen()
            status = begin("service", "status")
            try:
                peer, _ = listener.accept()
                with peer, peer.makefile("rb") as request:
                    peer.settimeout(2)
                    require(json.loads(request.readline()) == {"Admission": None},
                            "service status did not send its admission query")
                out, err = status.communicate(timeout=5)
                require((status.returncode, out, err) == (
                    125, "", ADMISSION_ERROR + "incomplete or oversized control message\n"
                ), (out, err))
            finally:
                kill_wait(status)

        cli("service", "status", code=125, out="", stderr=diagnostic + refused)
        require(endpoint.is_socket(), "status removed the stale control socket")

        start()
        cli("service", "status", out="admission=open\n", stderr="")
        mode(cli, "pause", "paused")
        denied(cli, root)
        stop()
        start()
        mode(cli, "status", "paused")
        mode(cli, "resume", "open")
        cli("run", "--key", C, "--", *NEXT, out="next")
        print("PASS uninstrumented pause survived restart and resume admitted the same fresh key")


def drain(client, server, root):
    with fixture(client, server, root) as (cli, start, stop, begin):
        cli("service", "status", code=125, out="", err="could not be confirmed")
        start()
        mode(cli, "status", "open")
        cli("status", out="")
        require(not (root / "admission").exists(), "reading default rewrote legacy state")
        cli("submit", "--key", A, "--", *HOLD, out=A + "\n")
        until((root / "a-started").exists, "fixture workload did not start")
        cli("submit", "--key", B, "--", "/usr/bin/printf", "second", out=B + "\n")
        cli("submit", "--key", D, "--", "/usr/bin/touch", "unexpected-start", out=D + "\n")
        (root / "admission.fault").write_text("gate")
        pause = begin("service", "pause")
        fresh = None
        try:
            until((root / "admission-cut").exists, "pause did not reach the actual rename")
            fresh = begin("submit", "--key", C, "--", *NEXT)
            until((root / "fresh-enqueued").exists, "fresh request did not reach the scheduler mailbox")
            require(pause.poll() is None and fresh.poll() is None and not (root / f"{C}.json").exists(),
                    "a reply or new job record appeared before the pause committed")
            (root / "commit-admission").touch()
            out, err = pause.communicate(timeout=5)
            require((pause.returncode, out, err) == (0, "admission=paused\n", ""), (out, err))
            out, err = fresh.communicate(timeout=5)
            require(not (root / f"{C}.json").exists(), IGNORED)
            require(fresh.returncode == 125 and not out and DENIED in err, (out, err))
        finally:
            (root / "commit-admission").touch()
            kill_wait(pause)
            kill_wait(fresh)
        (root / "admission.fault").unlink()
        paused = root / "admission"
        saved_inode = paused.stat().st_ino
        mode(cli, "pause", "paused")
        require(paused.stat().st_ino == saved_inode, "idempotent pause rewrote confirmed state")
        require([line.split()[0] for line in cli("status").splitlines()] == [A, B, D],
                "ordinary status added an admission entry")
        cli("cancel", D)
        cli("wait", D, code=125, err="cancelled")
        cli("submit", "--key", A, "--", *HOLD, out=A + "\n")
        cli("run", "--", *NEXT, code=125, out="", err=DENIED)
        cli("submit", "--key-file", "proposed", "--", *NEXT, code=125, out="", err=DENIED)
        proposal = (root / "proposed").read_text().strip()
        cli("status", proposal, code=125, out="", err="unknown job ID")
        (root / "release").touch()
        cli("wait", A, code=7, out="first", err="diagnostic")
        cli("wait", B, out="second")
        require(not (root / "unexpected-start").exists(), "cancelled queued job started")
        stop()
        cli("service", "status", code=125, out="", err="could not be confirmed")
        start()
        mode(cli, "status", "paused")
        denied(cli, root)
        mode(cli, "resume", "open")
        cli("run", "--key-file", "proposed", "--", *NEXT, out="next")
        require((root / f"{proposal}.json").exists(), "proposed identity changed on retry")
        print("PASS committed pause: in-flight submit refused, accepted work drained, same-key rejoin and caller proposal survived")


def write_failure(client, server, root, edge):
    with fixture(client, server, root) as (cli, start, stop, _):
        start()
        mode(cli, "pause", "paused")
        if edge == "before":
            mode(cli, "resume", "open")
        fault = root / "admission.fault"
        fault.write_text(edge)
        action = "pause" if edge == "before" else "resume"
        cli("service", action, code=125, out="", err=f"injected admission failure {edge} rename")
        require(json.loads((root / "admission").read_text()) == "open", "wrong bytes at fault boundary")
        mode(cli, "status", "unconfirmed")
        denied(cli, root, "service admission is unconfirmed; no request was accepted")
        fault.unlink()
        mode(cli, "status", "unconfirmed")
        if edge == "before":
            mode(cli, "pause", "paused")
            denied(cli, root)
            mode(cli, "resume", "open")
        else:
            stop()
            start()
            mode(cli, "status", "open")
        cli("run", "--key", C, "--", *NEXT, out="next")
        print(f"PASS {edge} rename: {action} failed, fresh request refused, confirmed recovery reopened")


def main(client):
    repo = Path(__file__).resolve().parents[2]
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="wc-admission-") as scratch:
        root = Path(scratch)
        confirmed_state(client, root / "ordinary")
        source = root / "source"
        source.mkdir()
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copy2(repo / name, source)
        shutil.copytree(repo / "src", source / "src")
        replace_once(source / "src/storage.rs", PERSIST, FAULT)
        replace_once(source / "src/server.rs", ENQUEUE,
                     f'''    let fresh_race = matches!(&request, Request::Submit {{ id, .. }} if id == "{C}")
        && Path::new("admission-cut").exists();
{ENQUEUE}
    if fresh_race {{
        fs::write("fresh-enqueued", b"")?;
    }}''')
        instrumented = build(source)
        drain(client, instrumented, root / "drain")
        for edge in ("before", "after"):
            write_failure(client, instrumented, root / edge, edge)

        saved = "if self.admission != Some(Admission::Open) {"
        replace_once(source / "src/scheduler.rs", saved, "if false {")
        mutant = build(source)
        scenario = root / "mutant"
        with fixture(client, mutant, scenario) as (cli, start, _, _):
            start()
            mode(cli, "pause", "paused")
            try:
                denied(cli, scenario)
            except RuntimeError as error:
                require(str(error) == IGNORED and (scenario / f"{C}.json").exists(), error)
                print(f"PASS admission mutant detected: {error}")
            else:
                raise RuntimeError("paused test accepted the ignore-admission mutant")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True))
