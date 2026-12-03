"""Inductive refinement of a durable grant through one private owner handoff."""

from typing import NamedTuple

import z3


(IDLE, HANDOFF, CLAIMED, READY, GO_QUEUED, AUTHORIZED, SPAWNED_UNJOINED,
 RUNNING, EXITED, NO_LAUNCH, SPAWN_FAILED, OWNER_LOST) = range(12)
NO_RECEIPT, NOT_LAUNCHED, REJECTED, ORIGINAL_EXIT = range(4)


class State(NamedTuple):
    granted: z3.BoolRef
    permit: z3.BoolRef
    issuer_open: z3.BoolRef
    directory_claimed: z3.BoolRef
    phase: z3.ArithRef
    # Ghost evidence is independent of the operational phase and its guards.
    received_go: z3.BoolRef
    starts: z3.ArithRef
    original: z3.ArithRef
    receipt: z3.ArithRef
    receipt_data: z3.ArithRef
    adopted: z3.ArithRef
    adopted_data: z3.ArithRef
    adopted_mismatch: z3.BoolRef
    deferred_cancel: z3.BoolRef
    running_cancel_seen: z3.BoolRef
    term_attempted: z3.BoolRef


def state(name):
    return State(
        z3.Bool(name + "_granted"),
        z3.Bool(name + "_permit"),
        z3.Bool(name + "_issuer_open"),
        z3.Bool(name + "_directory_claimed"),
        z3.Int(name + "_phase"),
        z3.Bool(name + "_received_go"),
        z3.Int(name + "_starts"),
        z3.Int(name + "_original"),
        z3.Int(name + "_receipt"),
        z3.Int(name + "_receipt_data"),
        z3.Int(name + "_adopted"),
        z3.Int(name + "_adopted_data"),
        z3.Bool(name + "_adopted_mismatch"),
        z3.Bool(name + "_deferred_cancel"),
        z3.Bool(name + "_running_cancel_seen"),
        z3.Bool(name + "_term_attempted"),
    )


def update(s, t, **changes):
    return z3.And(*(getattr(t, key) == changes.get(key, value)
                   for key, value in s._asdict().items()))


def initial(s):
    return z3.And(z3.Not(s.granted), z3.Not(s.permit), z3.Not(s.directory_claimed),
                  s.phase == IDLE, z3.Not(s.issuer_open), z3.Not(s.received_go), s.starts == 0,
                  s.original == 0, s.receipt == NO_RECEIPT, s.receipt_data == 0,
                  s.adopted == NO_RECEIPT, s.adopted_data == 0,
                  z3.Not(s.adopted_mismatch), z3.Not(s.deferred_cancel),
                  z3.Not(s.running_cancel_seen), z3.Not(s.term_attempted))


def grant(s, t):
    return z3.And(z3.Not(s.granted), update(s, t, granted=True, permit=True))


def start_owner(s, t):
    return z3.And(s.permit, update(s, t, permit=False, issuer_open=True, phase=HANDOFF))


def claim_directory(s, t, reuse_directory=False):
    return z3.And(s.phase == HANDOFF, s.granted, z3.Or(z3.Not(s.directory_claimed), reuse_directory),
                  update(s, t, directory_claimed=True, phase=CLAIMED))


def ready(s, t):
    return z3.And(s.phase == CLAIMED, s.issuer_open, update(s, t, phase=READY))


def write_go(s, t):
    return z3.And(s.phase == READY, s.issuer_open,
                  update(s, t, issuer_open=False, phase=GO_QUEUED))


def receive_go(s, t):
    return z3.And(s.phase == GO_QUEUED, update(s, t, phase=AUTHORIZED, received_go=True))


def issuer_lost(s, t):
    # Closing the endpoint cannot retract GO already queued in the kernel socket.
    return update(s, t, permit=False, issuer_open=False)


def pre_go_eof(s, t, eof_as_go=False):
    before_go = z3.Or(s.phase == CLAIMED, s.phase == READY)
    after_eof = AUTHORIZED if eof_as_go else NO_LAUNCH
    return z3.And(before_go, z3.Not(s.issuer_open), update(s, t, phase=after_eof))


def owner_lost(s, t):
    return z3.And(s.phase != IDLE, update(s, t, issuer_open=False, phase=OWNER_LOST))


def physical_start(s, t):
    return z3.And(s.phase == AUTHORIZED,
                  update(s, t, phase=SPAWNED_UNJOINED, starts=s.starts + 1))


def reject_pending_cancel(s, t, defer=False):
    # An authenticated pending reply carries no authority to cancel on join.
    return z3.And(z3.Or(s.phase == AUTHORIZED, s.phase == SPAWNED_UNJOINED),
                  update(s, t, deferred_cancel=z3.Or(s.deferred_cancel, defer)))


def join_launch(s, t):
    return z3.And(s.phase == SPAWNED_UNJOINED,
                  update(s, t, phase=RUNNING, deferred_cancel=False,
                         term_attempted=z3.Or(s.term_attempted, s.deferred_cancel)))


def cancel_running(s, t):
    # Abstract the path that reaches a TERM attempt. OwnedGroup checks the
    # pinned child and one-attempt guard once this authenticated request arrives.
    return z3.And(s.phase == RUNNING,
                  update(s, t, running_cancel_seen=True, term_attempted=True))


def spawn_rejected(s, t):
    return z3.And(s.phase == AUTHORIZED, update(s, t, phase=SPAWN_FAILED))


def complete(s, t):
    # One opaque value represents the original outcome and both capture manifests.
    original = z3.Int("observed_outcome_and_captures")
    return z3.And(s.phase == RUNNING, update(s, t, phase=EXITED, original=original))


def publish(s, t):
    kind = z3.If(s.phase == EXITED, ORIGINAL_EXIT,
                 z3.If(s.phase == NO_LAUNCH, NOT_LAUNCHED, REJECTED))
    return z3.And(s.receipt == NO_RECEIPT,
                  z3.Or(s.phase == EXITED, s.phase == NO_LAUNCH, s.phase == SPAWN_FAILED),
                  update(s, t, receipt=kind,
                         receipt_data=z3.If(s.phase == EXITED, s.original, 0)))


def adopt(s, t, id_matches, nonce_matches, ignore_nonce=False):
    same_identity = z3.And(id_matches, nonce_matches)
    return z3.And(s.receipt != NO_RECEIPT, id_matches,
                  z3.Or(nonce_matches, ignore_nonce),
                  update(s, t, adopted=s.receipt, adopted_data=s.receipt_data,
                         adopted_mismatch=z3.Not(same_identity)))


def observe_or_retry(s, t):
    return update(s, t)


def reconstruct_channel(s, t):
    # Mutation: restart reconstructs a private channel from the durable grant.
    # Even this contender has to get past the original owner's exclusive directory.
    return z3.And(s.phase == OWNER_LOST, update(s, t, issuer_open=True, phase=HANDOFF))


def at_most_one_physical_start(s):
    return s.starts <= 1


def start_requires_go(s):
    return z3.Implies(s.starts > 0, s.received_go)


def exact_receipt_identity(s):
    return z3.Implies(s.adopted != NO_RECEIPT, z3.Not(s.adopted_mismatch))


def term_requires_running_cancel(s):
    return z3.Implies(s.term_attempted, s.running_cancel_seen)


def claims(s):
    return z3.And(
        at_most_one_physical_start(s), start_requires_go(s), exact_receipt_identity(s),
        term_requires_running_cancel(s),
        z3.Implies(s.receipt == NOT_LAUNCHED, z3.And(z3.Not(s.received_go), s.starts == 0)),
        z3.Implies(s.receipt == REJECTED, z3.And(s.received_go, s.starts == 0)),
        z3.Implies(s.receipt == ORIGINAL_EXIT,
                   z3.And(s.starts == 1, s.receipt_data == s.original)),
        z3.Implies(s.adopted != NO_RECEIPT,
                   z3.And(s.adopted == s.receipt, s.adopted_data == s.receipt_data)),
    )


def certificate(s):
    return z3.And(
        s.phase >= IDLE, s.phase <= OWNER_LOST,
        s.receipt >= NO_RECEIPT, s.receipt <= ORIGINAL_EXIT,
        s.adopted >= NO_RECEIPT, s.adopted <= ORIGINAL_EXIT,
        z3.Implies(s.permit, z3.And(s.granted, s.phase == IDLE)),
        z3.Implies(s.issuer_open, z3.And(s.phase >= HANDOFF, s.phase <= READY)),
        z3.Implies(s.phase != IDLE, s.granted),
        z3.Implies(s.directory_claimed, z3.And(s.granted, s.phase != IDLE, s.phase != HANDOFF)),
        z3.Implies(z3.And(s.phase >= CLAIMED, s.phase <= SPAWN_FAILED), s.directory_claimed),
        z3.Implies(s.received_go, s.directory_claimed),
        z3.Implies(s.phase <= GO_QUEUED, z3.Not(s.received_go)),
        z3.Implies(z3.Or(s.phase == AUTHORIZED, s.phase == SPAWNED_UNJOINED,
                         s.phase == RUNNING, s.phase == EXITED, s.phase == SPAWN_FAILED),
                   s.received_go),
        z3.Not(s.deferred_cancel), term_requires_running_cancel(s),
        z3.Implies(s.phase == NO_LAUNCH, z3.Not(s.received_go)),
        s.starts >= 0, s.starts <= z3.If(s.received_go, 1, 0),
        z3.Implies(s.receipt == NOT_LAUNCHED, z3.Not(s.received_go)),
        z3.Implies(s.receipt == REJECTED, z3.And(s.received_go, s.starts == 0)),
        z3.Implies(s.receipt == ORIGINAL_EXIT,
                   z3.And(s.starts == 1, s.receipt_data == s.original)),
        z3.Implies(s.adopted != NO_RECEIPT,
                   z3.And(z3.Not(s.adopted_mismatch), s.adopted == s.receipt,
                          s.adopted_data == s.receipt_data)),
        z3.Implies(z3.Or(s.phase < SPAWNED_UNJOINED, s.phase == NO_LAUNCH,
                         s.phase == SPAWN_FAILED), s.starts == 0),
        z3.Implies(z3.Or(s.phase == SPAWNED_UNJOINED, s.phase == RUNNING,
                         s.phase == EXITED), s.starts == 1),
        z3.Implies(s.receipt != NO_RECEIPT,
                   z3.And(s.directory_claimed, z3.Or(s.phase == EXITED, s.phase == NO_LAUNCH,
                                                    s.phase == SPAWN_FAILED, s.phase == OWNER_LOST))),
        z3.Implies(s.phase == EXITED, z3.Or(s.receipt == NO_RECEIPT, s.receipt == ORIGINAL_EXIT)),
        z3.Implies(s.phase == NO_LAUNCH, z3.Or(s.receipt == NO_RECEIPT, s.receipt == NOT_LAUNCHED)),
        z3.Implies(s.phase == SPAWN_FAILED, z3.Or(s.receipt == NO_RECEIPT, s.receipt == REJECTED)),
    )


def trace(actions):
    steps = [state(f"handoff_{i}") for i in range(len(actions) + 1)]
    return [initial(steps[0]), *(action(s, t) for action, s, t
                                 in zip(actions, steps, steps[1:]))], steps[-1]


def verify_handoff(check):
    s, t = state("handoff_s"), state("handoff_t")
    id_matches, nonce_matches = z3.Bools("id_matches nonce_matches")
    adopt_any = lambda s, t: adopt(s, t, id_matches, nonce_matches)
    actions = [grant, start_owner, claim_directory, ready, write_go, receive_go, issuer_lost,
               pre_go_eof, owner_lost, physical_start, reject_pending_cancel, join_launch,
               cancel_running, spawn_rejected, complete, publish, observe_or_retry]
    check("handoff base: initial state violates certificate",
          [initial(s), z3.Not(certificate(s))], z3.unsat)
    for action in actions:
        check(f"handoff step: {action.__name__} violates certificate",
              [certificate(s), action(s, t), z3.Not(certificate(t))], z3.unsat)
    check("handoff step: receipt adoption violates certificate",
          [certificate(s), adopt_any(s, t), z3.Not(certificate(t))], z3.unsat)
    check("handoff safety: certificate permits a safety violation",
          [certificate(s), z3.Not(claims(s))], z3.unsat)

    # The following queries check explicit bounded traces independently of induction.
    def run_trace(label, actions, witness, expected):
        constraints, last = trace(actions)
        check(label, [*constraints, witness(last)], expected)

    before = [grant, start_owner, claim_directory, ready]
    spawned = [*before, write_go, issuer_lost, receive_go, physical_start]
    launched = [*spawned, join_launch]
    finished = [*launched, complete, publish, owner_lost, observe_or_retry]
    matched = lambda s, t: adopt(s, t, True, True)
    wrong_id = lambda s, t: adopt(s, t, False, True)
    wrong_nonce = lambda s, t: adopt(s, t, True, False)
    wrong_nonce_mutant = lambda s, t: adopt(s, t, True, False, ignore_nonce=True)
    premature_go = lambda s, t: pre_go_eof(s, t, eof_as_go=True)
    reuse_directory = lambda s, t: claim_directory(s, t, reuse_directory=True)
    defer_rejected = lambda s, t: reject_pending_cancel(s, t, defer=True)

    run_trace("handoff witness: pre-GO EOF proves no launch",
              [*before, issuer_lost, pre_go_eof, publish, matched],
              lambda s: z3.And(s.adopted == NOT_LAUNCHED, s.starts == 0), z3.sat)
    run_trace("handoff stable: losing issuer before exclusive claim cannot arm READY",
              [grant, start_owner, issuer_lost, claim_directory, ready],
              lambda s: s.phase == READY, z3.unsat)
    run_trace("handoff witness: owner lost after GO write may have zero starts and no receipt",
              [*before, write_go, issuer_lost, owner_lost],
              lambda s: z3.And(s.starts == 0, s.receipt == NO_RECEIPT), z3.sat)
    run_trace("handoff witness: GO can be delivered after issuer loss; owner loss stays ambiguous",
              [*launched, owner_lost, observe_or_retry],
              lambda s: z3.And(s.starts == 1, s.receipt == NO_RECEIPT), z3.sat)
    run_trace("handoff witness: worker lost after physical start and before join has no receipt",
              [*spawned, owner_lost, observe_or_retry],
              lambda s: z3.And(s.starts == 1, s.receipt == NO_RECEIPT), z3.sat)
    run_trace("handoff stable: an unjoined child cannot publish an original receipt",
              [*spawned, publish],
              lambda s: s.receipt != NO_RECEIPT, z3.unsat)
    run_trace("handoff stable NoDeferredTerm: reject pending then join without a retry",
              [*spawned, reject_pending_cancel, join_launch],
              lambda s: z3.Not(term_requires_running_cancel(s)), z3.unsat)
    run_trace("handoff witness: pending refusal preserves the original outcome and zero TERM",
              [*spawned, reject_pending_cancel, join_launch, complete, publish],
              lambda s: z3.And(s.receipt == ORIGINAL_EXIT, z3.Not(s.term_attempted)), z3.sat)
    run_trace("handoff witness: a fresh cancel after join can attempt TERM",
              [*spawned, reject_pending_cancel, join_launch, cancel_running],
              lambda s: z3.And(s.running_cancel_seen, s.term_attempted), z3.sat)
    run_trace("handoff mutant NoDeferredTerm: rejected cancel is latched until join",
              [*spawned, defer_rejected, join_launch],
              lambda s: z3.Not(term_requires_running_cancel(s)), z3.sat)
    run_trace("handoff witness: definite rejection after GO records a spawn failure",
              [*before, write_go, receive_go, spawn_rejected, publish, matched],
              lambda s: z3.And(s.starts == 0, s.adopted == REJECTED), z3.sat)
    run_trace("handoff witness: exact receipt retains original outcome and both captures",
              [*finished, matched],
              lambda s: z3.And(s.adopted == ORIGINAL_EXIT, s.original != 0,
                               s.adopted_data == s.original), z3.sat)
    for mismatch, action in [("request ID", wrong_id), ("nonce", wrong_nonce)]:
        run_trace(f"handoff stable refuses a mismatched {mismatch} receipt",
                  [*finished, action], lambda s: s.adopted != NO_RECEIPT, z3.unsat)
    run_trace("handoff stable: retry/status cannot issue another GO",
              [*launched, owner_lost, observe_or_retry, write_go, receive_go, physical_start],
              lambda s: s.starts == 2, z3.unsat)
    run_trace("handoff exclusive directory refuses a reconstructed channel",
              [*launched, owner_lost, reconstruct_channel, claim_directory],
              lambda s: s.phase == CLAIMED, z3.unsat)
    run_trace("handoff mutant StartRequiresGO: premature EOF treated as GO",
              [*before, issuer_lost, premature_go, physical_start],
              lambda s: z3.Not(start_requires_go(s)), z3.sat)
    run_trace("handoff mutant AtMostOnePhysicalStart: replay reconstructs authority",
              [*launched, owner_lost, reconstruct_channel, reuse_directory, ready,
               write_go, receive_go, physical_start],
              lambda s: z3.Not(at_most_one_physical_start(s)), z3.sat)
    run_trace("handoff mutant ExactReceiptIdentity: adoption ignores nonce",
              [*finished, wrong_nonce_mutant],
              lambda s: z3.Not(exact_receipt_identity(s)), z3.sat)
