"""Design proof for a single logical request. Run with z3-solver==4.13.4.0."""

from typing import NamedTuple

import z3

from owner_handoff import verify_handoff


class State(NamedTuple):
    # spent is durable. A grant in hand is local to one executor and is lost on crash.
    spent: z3.BoolRef
    permit: z3.BoolRef
    # Ghost counters record the actual number of these events, including before a crash.
    grants: z3.ArithRef
    spawns: z3.ArithRef


def state(name):
    return State(z3.Bool(name + "_spent"), z3.Bool(name + "_permit"),
                 z3.Int(name + "_grants"), z3.Int(name + "_spawns"))


def initial(s):
    return z3.And(z3.Not(s.spent), z3.Not(s.permit), s.grants == 0, s.spawns == 0)


def grant_event(s, t):
    return z3.And(t.spent, t.permit, t.grants == s.grants + 1, t.spawns == s.spawns)


def authorize_first(s, t):
    return z3.And(z3.Not(s.spent), grant_event(s, t))


def spawn_with_permit(s, t):
    return z3.And(s.permit, t.spent == s.spent, z3.Not(t.permit),
                  t.grants == s.grants, t.spawns == s.spawns + 1)


def crash(s, t):
    return z3.And(t.spent == s.spent, z3.Not(t.permit),
                  t.grants == s.grants, t.spawns == s.spawns)


def retry_or_reconnect(s, t):
    # The same caller-stable key looks up the existing durable decision.
    return z3.And(*(a == b for a, b in zip(s, t)))


def invariant(s):
    return z3.And(s.grants == z3.If(s.spent, 1, 0),
                  s.spawns >= 0, s.spawns + z3.If(s.permit, 1, 0) <= s.grants)


def safe(s):
    return z3.And(s.grants <= 1, s.spawns <= 1)


def check(label, constraints, expected):
    solver = z3.SolverFor("QF_LIA")
    solver.add(*constraints)
    actual = solver.check()
    print(f"{label}: {actual}")
    if actual != expected:
        raise SystemExit(f"expected {expected}; got {actual}")
    return solver


def main():
    print("Z3", z3.get_version_string())
    s, t = state("s"), state("t")
    # Free symbols range over both booleans and all mathematical integers. An
    # unsatisfiable negation discharges each universally quantified proof obligation.
    check("base: initial state violates invariant", [initial(s), z3.Not(invariant(s))], z3.unsat)
    actions = [authorize_first, spawn_with_permit, crash, retry_or_reconnect]
    for action in actions:
        check(f"step: {action.__name__} violates invariant",
              [invariant(s), action(s, t), z3.Not(invariant(t))], z3.unsat)
    check("safety: invariant permits a duplicate grant or spawn",
          [invariant(s), z3.Not(safe(s))], z3.unsat)

    # Reachable mutation: a retry is treated as new despite durable consumption.
    # Only the guard on the second grant differs. Keep the logical-request ghost
    # counters across the crash so a second OS side effect remains detectable.
    a, b, c, d, e, f = [state(f"trace_{i}") for i in range(6)]
    prefix = [initial(a), authorize_first(a, b), spawn_with_permit(b, c), crash(c, d)]
    suffix = [spawn_with_permit(e, f), f.spawns == 2]
    check("stable retry after a lost response allows a second spawn",
          [*prefix, retry_or_reconnect(d, e), *suffix], z3.unsat)
    solver = check("negative control: reauthorizing on retry allows a second spawn",
                   [*prefix, grant_event(d, e), *suffix], z3.sat)
    print("negative trace (grants, spawns):",
          [(solver.model()[step.grants].as_long(), solver.model()[step.spawns].as_long())
           for step in (a, b, c, d, e, f)])


if __name__ == "__main__":
    main()
    verify_handoff(check)
