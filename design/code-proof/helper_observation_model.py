"""Explore expiry, delayed observation publication, and reboot in one state directory."""

from collections import deque
from dataclasses import dataclass, replace


@dataclass(frozen=True)
class State:
    writer: str = "before-receipt"
    expiry: str = "start"
    retained: bool = True
    name: str = "absent"
    synced_name: str = "absent"
    fd_linked: bool = False
    restart: bool = False


def steps(state, mutant):
    s = state
    if s.restart:
        if s.writer == "stopped":
            keep = s.retained or mutant == "skip-replay-prune"
            yield "replay", replace(s, writer="done", expiry="done" if not s.retained else "start",
                                      name=s.name if keep else "absent")
        return
    if s.writer == "before-receipt":
        yield "durable receipt and retired socket", replace(s, writer="reserve")
    if s.writer == "reserve":
        yield "reserve optional descriptor", replace(s, writer="recheck", name="empty",
                                                       fd_linked=True)
    if s.writer == "recheck":
        if s.retained or mutant == "skip-writer-recheck":
            yield "writer checks retained row", replace(s, writer="publish")
        else:
            yield "writer observes expiry and discards", replace(s, writer="done", name="absent",
                                                                 fd_linked=False)
    if s.writer == "publish":
        yield "publish on held descriptor", replace(s, writer="done",
                                                     name="data" if s.fd_linked else s.name,
                                                     fd_linked=False)

    if s.writer != "before-receipt":
        if s.expiry == "start":
            if mutant == "unlink-before-expiry":
                yield "unlink while row is retained", replace(s, name="absent", fd_linked=False,
                                                                expiry="commit")
            else:
                yield "commit audit expiry", replace(s, retained=False, expiry="unlink",
                                                      synced_name=s.name)
        if s.expiry == "unlink":
            yield "unlink expired name", replace(s, name="absent", fd_linked=False, expiry="done")
        if s.expiry == "commit":
            yield "commit expiry after unlink", replace(s, retained=False, expiry="done",
                                                         synced_name=s.name)
        if s.name != s.synced_name:
            yield "filesystem persists optional entry", replace(s, synced_name=s.name)
        # The optional write and unlink are unsynced. A crash may retain either
        # the previously durable name or a later physical state of that entry.
        for name in {s.synced_name, s.name}:
            yield f"crash leaves {name}", replace(s, writer="stopped", name=name, fd_linked=False,
                                                  restart=True)


def explore(mutant=None):
    initial = State()
    seen = {initial}
    queue = deque([(initial, ())])
    while queue:
        state, path = queue.popleft()
        if not state.retained and state.writer == state.expiry == "done" and state.name != "absent":
            return len(seen), path
        for name, successor in steps(state, mutant):
            if successor not in seen:
                seen.add(successor)
                queue.append((successor, (*path, name)))
    return len(seen), ()


if __name__ == "__main__":
    count, violation = explore()
    assert not violation, violation
    print(f"PASS {count} states: expiry and replay leave no linked retired observation")
    for mutation in ("skip-writer-recheck", "unlink-before-expiry", "skip-replay-prune"):
        _, violation = explore(mutation)
        assert violation, mutation
        print(f"PASS {mutation}: {' -> '.join(violation)}")
