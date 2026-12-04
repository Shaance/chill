"""Bounded exhaust of actor retirement, ordinary resume, removal and lost CLI."""
from collections import deque
from dataclasses import dataclass, replace


@dataclass(frozen=True)
class Owner:
    control: str = "present"
    row: str = "unadopted"


@dataclass(frozen=True)
class State:
    installed: bool = True
    loaded: bool = True
    admission: str = "open"
    work: str = "idle"  # a released owner still has no accepted terminal proof
    removal: str = "none"  # the CLI or child holding the per-user lifecycle lock
    queued: bool = False
    tracked_child: bool = False
    local_execution: bool = False  # independent of the scheduler's child handle
    diagnostic_endpoint_live: bool = False
    owner: Owner | None = None  # one locally tracked child after exact core publication


def tracked_owner_blocks(owner, mutant):
    if owner is None:
        return False
    terminal = owner.row == "exact" or (mutant == "ignore-generation" and owner.row == "wrong")
    retired = owner.control == "retired" or mutant == "ignore-control"
    return not (terminal and retired) or mutant == "hold-diagnostic-tail"


def transitions(state, mutant):
    s = state
    if s.loaded and s.admission == "open":
        yield "pause", replace(s, admission="paused")
        if not s.queued:
            yield "submit", replace(s, queued=True)
    if s.loaded and s.queued and s.work == "idle":
        yield "grant queued work", replace(
            s, work="held", queued=False, tracked_child=True, local_execution=True,
        )
    if s.work in ("held", "released"):
        if s.owner is None and not s.diagnostic_endpoint_live:
            owner = Owner() if s.tracked_child else None
            yield "publish exact core receipt", replace(
                s, work="finished", tracked_child=False, local_execution=False,
                owner=owner, diagnostic_endpoint_live=s.local_execution,
            )
        else:
            yield "settle next core job", replace(
                s, work="idle", tracked_child=False, local_execution=False,
            )
        if s.loaded and s.work == "held":
            tracked = s.tracked_child and mutant != "forget-child-on-release"
            yield "operator release with owner unresolved", replace(s, work="released", tracked_child=tracked)
        if not s.loaded:
            yield "verify new boot on the same host", replace(s, work="idle")
    if s.loaded and s.work == "finished":
        owner = replace(s.owner, row="exact") if s.owner is not None else None
        yield "adopt exact Exited row", replace(s, work="idle", owner=owner)
    if s.diagnostic_endpoint_live or (s.owner is not None and s.owner.control != "retired"):
        retired = replace(s.owner, control="retired") if s.owner is not None else None
        yield "retire exact control endpoint", replace(
            s, owner=retired, diagnostic_endpoint_live=False,
        )
    elif s.owner is not None:
        yield "optional writer exits", replace(s, owner=None)
    if s.loaded and s.removal == "none" and (s.queued or s.work != "idle" or s.diagnostic_endpoint_live or s.owner is not None):
        # The replacement has no locally launched child. A retained queued row
        # still blocks offline retirement until replay abandons it.
        yield "lose scheduler", replace(
            s, loaded=False, tracked_child=False, owner=None,
            local_execution=False, diagnostic_endpoint_live=False,
        )
    if ((s.loaded or not s.installed) and s.admission == "paused") or (s.loaded and mutant == "legacy-resume"):
        yield "ordinary resume", replace(s, admission="open")
    unlocked = (s.removal == "none" or mutant == "no-lock"
                or (s.removal == "detached-bootout" and mutant == "drop-child-lock"))
    if s.loaded and s.admission == "retiring-visible":
        admission = s.admission if mutant == "skip-visible-confirmation" else "retiring"
        yield "ordinary Open refused", replace(s, admission=admission)
        if s.installed and unlocked:
            yield "managed Open refused", replace(s, admission=admission, removal="resume-recheck")
    elif s.installed and unlocked and (s.admission != "retiring" or s.work == "idle"):
        if s.loaded:
            yield "managed resume", replace(s, admission="open")
        else:
            work = "idle" if s.work == "finished" else s.work
            yield "managed resume", replace(s, loaded=True, admission="open", work=work, queued=False)
    if s.removal == "resume-recheck":
        if s.admission == "retiring" and s.work == "idle":
            yield "typed Retiring permits guarded recovery", replace(s, admission="open", removal="none")
        else:
            yield "managed resume stops closed", replace(s, removal="none")
    if s.installed and s.removal == "none":
        drained = s.work == "idle" or (s.work == "finished" and mutant == "allow-unadopted-online")
        idle = drained and not s.queued and not tracked_owner_blocks(s.owner, mutant)
        if s.loaded and s.admission == "paused" and idle:
            yield "retiring rename fails sync", replace(s, admission="retiring-visible")
        if s.loaded and s.admission in ("paused", "retiring", "retiring-visible") and (idle or mutant == "ignore-owner"):
            yield "durably retire", replace(s, admission="retiring", removal="before-bootout")
        settled = s.work in ("idle", "finished") and not s.queued
        if not s.loaded and (settled or mutant == "ignore-offline-owner"):
            yield "durably retire offline", replace(s, admission="retiring", removal="after-bootout")
    if not s.installed and s.admission == "retiring" and s.removal == "none":
        yield "retry finalization", replace(s, removal="finalize")
    if s.removal == "before-bootout":
        yield "start bootout", replace(s, removal="during-bootout")
    if s.removal == "during-bootout":
        yield "removal client dies", replace(s, removal="detached-bootout")
        yield "complete bootout", replace(s, loaded=False, removal="after-bootout", owner=None)
    if s.removal == "detached-bootout":
        yield "complete bootout", replace(s, loaded=False, removal="none", owner=None)
    if s.removal == "after-bootout":
        yield "unlink owned assets", replace(s, installed=False, removal="finalize")
    if s.removal == "finalize":
        yield "restore Paused", replace(s, admission="paused", removal="none")
    if s.removal in ("before-bootout", "after-bootout", "finalize"):
        yield "removal client dies", replace(s, removal="none")


def check(mutant, extra_starts=()):
    starts = [State(), State(loaded=False), State(loaded=False, work="released"), *extra_starts]
    seen = set(starts)
    queue = deque((start, ()) for start in starts)
    while queue:
        state, path = queue.popleft()
        for step, next_state in transitions(state, mutant):
            route = (*path, step)
            unresolved = state.queued or state.work not in ("idle", "finished")
            unsafe_owner = state.owner is not None and state.owner != Owner("retired", "exact")
            # Online retirement must drain the actor's holder even if an exact
            # receipt exists. Offline retirement can rely on that receipt directly.
            if step == "durably retire" and (state.queued or state.work != "idle"
                                             or unsafe_owner or state.diagnostic_endpoint_live):
                return len(seen), route
            if step == "complete bootout" and (unresolved or state.admission != "retiring"):
                return len(seen), route
            if step == "unlink owned assets" and (state.loaded or state.admission != "retiring" or unresolved):
                return len(seen), route
            if step == "restore Paused" and (state.loaded or state.installed or state.admission != "retiring"):
                return len(seen), route
            if next_state not in seen:
                seen.add(next_state)
                queue.append((next_state, route))
    return len(seen), None


def follow(state, *steps, mutant=None):
    for step in steps:
        state = dict(transitions(state, mutant)).get(step)
        if state is None:
            return None
    return state


def check_diagnostic_tail():
    published = follow(State(), "submit", "grant queued work", "publish exact core receipt")
    adopted = follow(published, "adopt exact Exited row")
    assert follow(adopted, "pause", "durably retire") is None
    ready = follow(adopted, "retire exact control endpoint", "submit", "pause")
    assert follow(ready, "durably retire") is None
    held = follow(ready, "grant queued work")
    assert follow(held, "durably retire") is None
    settled = follow(held, "settle next core job")
    retire = ("durably retire", "start bootout", "complete bootout", "unlink owned assets", "restore Paused")
    authorized = follow(settled, "durably retire")
    assert authorized is not None and authorized.owner == Owner("retired", "exact")
    done = follow(settled, *retire)
    assert done is not None and not done.installed
    assert follow(settled, *retire, mutant="hold-diagnostic-tail") is None
    print("PASS exact diagnostic-only child permits removal; waiting for its write strands progress")

    missing = State(admission="paused", owner=Owner("ambiguous", "exact"))
    wrong = State(admission="paused", owner=Owner("retired", "wrong"))
    assert check(None, (missing, wrong))[1] is None
    for mutant, start in (("ignore-control", missing), ("ignore-generation", wrong)):
        _, violation = check(mutant, (start,))
        assert violation, mutant
        print(f"PASS {mutant} negative control: {' -> '.join(violation)}")

    # Exact durable completion settles the workload even before socket retirement.
    offline = follow(published, "lose scheduler")
    assert follow(offline, "durably retire offline", "unlink owned assets", "restore Paused")
    replayed = follow(offline, "managed resume", "pause")
    assert follow(replayed, *retire)
    unresolved = follow(State(), "submit", "grant queued work", "lose scheduler")
    assert follow(unresolved, "durably retire offline") is None
    resumed_held = follow(unresolved, "managed resume", "pause")
    assert follow(resumed_held, "durably retire") is None
    print("PASS exact core receipt permits offline removal and recovery after scheduler loss")

    # Neither the old publisher nor startup rebuilds a parent-only Child handle.
    published_offline = follow(unresolved, "publish exact core receipt")
    assert follow(published_offline, "durably retire offline", "unlink owned assets", "restore Paused")
    recovered = follow(published_offline, "managed resume", "pause")
    finishing_after_replay = follow(resumed_held, "publish exact core receipt")
    assert finishing_after_replay is not None and finishing_after_replay.owner is None
    assert follow(finishing_after_replay, "durably retire") is None
    _, violation = check("allow-unadopted-online", (finishing_after_replay,))
    assert violation == ("durably retire",), violation
    print("PASS allow-unadopted-online negative control: replayed holder still needs adoption")
    adopted_late = follow(finishing_after_replay, "adopt exact Exited row")
    for state in (recovered, adopted_late):
        assert state is not None and state.owner is None
        assert follow(state, *retire)
    print("PASS owner publication before or after replay cannot recreate a lost child handle")


def managed_recovers_visible_retirement(mutant=None):
    cut = dict(transitions(State(admission="paused"), mutant))["retiring rename fails sync"]
    next_states = dict(transitions(cut, mutant))
    ordinary = next_states["ordinary Open refused"]
    assert ordinary.admission in ("retiring-visible", "retiring") and ordinary.removal == "none"
    assert "submit" not in next_states and "start bootout" not in next_states
    recheck = next_states["managed Open refused"]
    assert recheck == replace(ordinary, removal="resume-recheck")
    after_status = dict(transitions(recheck, mutant))
    assert "submit" not in after_status and "start bootout" not in after_status
    if after_status.get("typed Retiring permits guarded recovery") == State():
        return True
    assert after_status["managed resume stops closed"] == cut
    return False


def check_released_owner():
    started = follow(State(), "submit", "grant queued work", "pause")
    release = "operator release with owner unresolved"
    publish = "publish exact core receipt"
    adopt = "adopt exact Exited row"
    retired = "retire exact control endpoint"
    retire = "durably retire"

    released = follow(started, release)
    assert follow(released, retire) is None
    assert follow(released, "verify new boot on the same host") is None
    published = follow(released, publish)
    assert follow(published, retired, retire) is None
    adopted = follow(published, adopt)
    assert follow(adopted, retire) is None
    authorized = follow(adopted, retired, retire)
    assert authorized is not None and authorized.owner == Owner("retired", "exact")
    assert follow(published, retired, adopt, retire) == authorized
    forgotten = follow(started, release, publish, adopt, mutant="forget-child-on-release")
    assert forgotten is not None and forgotten.owner is None and forgotten.diagnostic_endpoint_live
    _, violation = check("forget-child-on-release")
    assert violation and release in violation and retired not in violation, violation
    print(f"PASS forget-child-on-release negative control: {' -> '.join(violation)}")

    offline = follow(released, "lose scheduler")
    assert follow(offline, "durably retire offline") is None
    rebooted = follow(offline, "verify new boot on the same host")
    assert follow(rebooted, "durably retire offline")
    assert follow(rebooted, "managed resume", "pause", retire)
    print("PASS verified reboot settles the released grant without fabricating an exact receipt")


if __name__ == "__main__":
    count, violation = check(None)
    assert violation is None, violation
    print(f"PASS {count} lifecycle states, no active bootout or reopened removal")
    for mutant in ("no-lock", "ignore-owner", "legacy-resume", "drop-child-lock", "ignore-offline-owner"):
        _, violation = check(mutant)
        assert violation, mutant
        print(f"PASS {mutant} negative control: {' -> '.join(violation)}")
    assert managed_recovers_visible_retirement()
    assert not managed_recovers_visible_retirement("skip-visible-confirmation")
    print("PASS managed resume recovers visible Retiring; skipping confirmation strands it")
    check_diagnostic_tail()
    check_released_owner()
