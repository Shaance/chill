"""Bounded exhaust of actor retirement, ordinary resume, removal and lost CLI."""
from collections import deque
from dataclasses import dataclass, replace


@dataclass(frozen=True)
class State:
    installed: bool = True
    loaded: bool = True
    admission: str = "open"
    work: str = "idle"  # a released owner still has no accepted terminal proof
    removal: str = "none"  # the CLI or child holding the per-user lifecycle lock


def transitions(state, mutant):
    s = state
    if s.loaded and s.admission == "open":
        yield "pause", replace(s, admission="paused")
        if s.work == "idle":
            yield "submit", replace(s, work="held")
    if s.work == "held":
        yield "observe terminal", replace(s, work="idle")
        yield "operator release with owner unresolved", replace(s, work="released")
    if s.work == "released":
        yield "exact receipt or verified new boot", replace(s, work="idle")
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
        yield "managed resume", replace(s, loaded=True, admission="open")
    if s.removal == "resume-recheck":
        if s.admission == "retiring" and s.work == "idle":
            yield "typed Retiring permits guarded recovery", replace(s, admission="open", removal="none")
        else:
            yield "managed resume stops closed", replace(s, removal="none")
    if s.installed and s.removal == "none":
        idle = s.work == "idle"
        if s.loaded and s.admission == "paused" and idle:
            yield "retiring rename fails sync", replace(s, admission="retiring-visible")
        if s.loaded and s.admission in ("paused", "retiring", "retiring-visible") and (idle or mutant == "ignore-owner"):
            yield "durably retire", replace(s, admission="retiring", removal="before-bootout")
        if not s.loaded and (s.work == "idle" or mutant == "ignore-offline-owner"):
            yield "durably retire offline", replace(s, admission="retiring", removal="after-bootout")
    if not s.installed and s.admission == "retiring" and s.removal == "none":
        yield "retry finalization", replace(s, removal="finalize")
    if s.removal == "before-bootout":
        yield "start bootout", replace(s, removal="during-bootout")
    if s.removal == "during-bootout":
        yield "removal client dies", replace(s, removal="detached-bootout")
        yield "complete bootout", replace(s, loaded=False, removal="after-bootout")
    if s.removal == "detached-bootout":
        yield "complete bootout", replace(s, loaded=False, removal="none")
    if s.removal == "after-bootout":
        yield "unlink owned assets", replace(s, installed=False, removal="finalize")
    if s.removal == "finalize":
        yield "restore Paused", replace(s, admission="paused", removal="none")
    if s.removal in ("before-bootout", "after-bootout", "finalize"):
        yield "removal client dies", replace(s, removal="none")


def check(mutant):
    starts = [State(), State(loaded=False), State(loaded=False, work="released")]
    seen = set(starts)
    queue = deque((start, ()) for start in starts)
    while queue:
        state, path = queue.popleft()
        for step, next_state in transitions(state, mutant):
            route = (*path, step)
            if step == "complete bootout" and (state.work != "idle" or state.admission != "retiring"):
                return len(seen), route
            if step == "unlink owned assets" and (state.loaded or state.admission != "retiring" or state.work != "idle"):
                return len(seen), route
            if step == "restore Paused" and (state.loaded or state.installed or state.admission != "retiring"):
                return len(seen), route
            if next_state not in seen:
                seen.add(next_state)
                queue.append((next_state, route))
    return len(seen), None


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
