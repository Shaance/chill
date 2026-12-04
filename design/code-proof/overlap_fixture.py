"""Owned shutdown shared by the synthetic and real-tool overlap drills."""

import json
import subprocess
import sys
import time

from probe import kill_wait, until


def spawn_submit(clients, job, binary, argv, **options):
    # A child can submit before an interruption prevents Popen from returning.
    clients[job] = None
    client = subprocess.Popen([binary, "submit", "--key", job, "--", *argv], **options)
    clients[job] = client
    return client


def settled(root, job):
    try:
        grant = json.loads((root / f"{job}.json").read_bytes())
        phase = grant["phase"]
        nonce = grant.get("nonce")
        if nonce is None:
            return phase in ("Cancelled", "OwnerDeparted", "Abandoned") or (
                isinstance(phase, dict) and set(phase) == {"OwnerUnverified"}
            )
        if not isinstance(nonce, list) or len(nonce) != 16 or any(
            type(byte) is not int or not 0 <= byte < 256 for byte in nonce
        ):
            return False
        if phase != "Abandoned" and (
            not isinstance(phase, dict) or set(phase) not in ({"Exited"}, {"SpawnFailed"})
        ):
            return False
        identity, _ = json.loads((root / job / "receipt").read_bytes())
        return identity == {"id": job, "nonce": nonce}
    except (OSError, KeyError, TypeError, ValueError):
        return False


def cleanup(root, gates, clients, daemon, original, *, command, timeout=10):
    """Release every owned gate and observe exact settlement before reaping."""
    failures = []

    def attempt(label, action, *args, **kwargs):
        try:
            return action(*args, **kwargs)
        except BaseException as error:
            failures.append((label, error))
            return None

    for gate in gates:
        attempt(f"open {gate.name} in {gate.parent.name}", gate.touch)

    # A submit can still be in its worker (for example, looking up PATH).
    # Closing its client does not establish that the server rejected it.
    deadline = time.monotonic() + timeout
    gate_deadline = deadline - timeout / 2

    def confirm(client):
        client.communicate(timeout=max(0.01, gate_deadline - time.monotonic()))
        if client.returncode != 0:
            raise RuntimeError(f"submit exited {client.returncode}; acceptance is uncertain")
        return True

    accepted = []
    for job, client in clients.items():
        if client is not None and attempt(f"confirm submit {job}", confirm, client):
            accepted.append(job)

    def all_owners_settled():
        pending = [job for job in clients if not settled(root, job)]
        return not pending and not list(root.glob("o-*"))

    def confirm_owners(until_time):
        try:
            until(all_owners_settled, "owned settlement not ready",
                  max(0, until_time - time.monotonic()))
        except RuntimeError:
            return False
        return True

    cancel_exits = []
    owners_settled = attempt("check owners after opening gates", confirm_owners, gate_deadline)
    if not owners_settled and daemon.poll() is None:
        # Only confirmed submissions from this disposable queue can be
        # cancelled. Chill validates the live owner before delivering TERM.
        for job in accepted:
            remaining = deadline - time.monotonic()
            if remaining > 0 and not settled(root, job):
                result = attempt(f"cancel fixture key {job}", command, "cancel", job,
                                 timeout=min(1, remaining))
                if result is not None:
                    cancel_exits.append(f"{job}={result.returncode}")
        owners_settled = attempt("check owners after cancellation", confirm_owners, deadline)

    for job, client in clients.items():
        if client is not None:
            attempt(f"reap submit client {job}", kill_wait, client)
    # The attempt owners are detached. Keep their daemon and state available if
    # any request may still be active, even after the submit client is gone.
    if owners_settled:
        attempt("reap daemon", kill_wait, daemon)
    else:
        state = "live" if daemon.poll() is None else "exited"
        keys = ", ".join(job for job in clients if not settled(root, job)) or "none"
        cancel_details = f"cancel exit statuses: {', '.join(cancel_exits)}; " if cancel_exits else ""
        failures.append(("owned settlement unconfirmed", RuntimeError(
            f"daemon left untouched; owned daemon PID {daemon.pid} ({state}); "
            f"binary {daemon.args[0]}; unconfirmed fixture keys: {keys}; "
            f"{cancel_details}see the recovery instructions in design/code-proof/README.md"
        )))
    if failures:
        message = "; ".join(f"{label}: {error}" for label, error in failures)
        if original is not None:
            print(f"Fixture cleanup unconfirmed: {message}; retained {root}", file=sys.stderr)
            return False
        raise RuntimeError(f"Fixture cleanup unconfirmed: {message}; retained {root}") from failures[0][1]
    return True
