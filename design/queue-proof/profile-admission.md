# Second grant for first-seen ordinary builds

[QueueReservationsProfile](QueueReservationsProfile.tla) adds the opt-in
profile decision to the existing [reservation model](QueueReservations.tla).
A grant, launch, owner exit, receipt and reconciliation use the base actions.
The earlier [exact-pair model](pair-qualification.md) and its evidence remain
on their original bytes.

The model gives jobs 1 and 2 different supported Cargo class keys, both with
configured estimates. A first grant still uses the base single-slot rule.
A second grant requires one existing reservation, fresh evidence in each
memory, paging, CPU and disk dimension, base healthy pressure evidence,
configured estimates for both reservations, and fitting budgets. Disk
space must cover its floor and both scratch estimates. The symbolic Server
budget gives the estimates and margin room. The symbolic Interactive budget
does not. These inputs describe a test configuration. They are not operating
cutoffs, and the model does not decide which paths or command lines count as
supported builds.

The Rust classifier keeps the same two estimate classes when a direct Cargo
invocation includes a recognized literal binary selector or absolute target
directory. An unrecognized invocation supplies no estimate for overlap.
The [CLI and configuration contract](../../docs/usage.md#experimental-opt-in-for-overlapping-cargo-work)
defines the accepted forms. Class availability is a model input. The model
does not parse argv, identify output volumes or measure concurrent compiler
work.

## Observe mode and recovery

The [scheduler](../../src/scheduler.rs) evaluates the same profile for a
contending FIFO head in observe mode, then returns before it can acquire a
launch permit. `second_slot_advice=eligible` is a counterfactual at capacity
one. The profile inputs would permit a second grant if grant mode were in
effect. The model's enforced `OverlapEligible` additionally requires
`OpenProfileSlot`, which means capacity two and one existing reservation.

Restarting with observe mode can recover an unresolved pair.
`RestartAtC1` preserves those reservations and resets the profile readings.
`RecoveryWaitsForDrain` forbids any new grant while either reservation
remains. After both settle, the base empty-slot rule permits a fresh FIFO
head under the usual serial checks. The recovery timeline witnesses the
pair and the remaining reservation. The base grant action covers the first
grant after the reservations drain.

The [native overlap fixture](../code-proof/overlap_cli.py) checks an eligible
observe result and denial cases through the CLI. Its fitting case requires
the contender to stay queued without a grant nonce, then run once after the
incumbent settles. The `restart-grant-to-observe` arm requires the recovered
incumbents to retain their grants and replay their original results, the
old queued key to become abandoned, and a fresh successor to run once
after both incumbents settle. The [paired-release drill](../code-proof/pair_release_faults.py)
separately checks runtime recovery and rejects incorrect recorded grant
links. The model's third-grant mutant tests an illegal grant against a
recovered pair. The model does not verify advice rendering, receipt bytes,
or host measurements.

## Witnesses and falsifiers

The first-seen witness starts empty. It takes the base grant and spawn for
job A, observes healthy pressure, and records fitting profile readings.
Job B then takes the same grant and spawn actions while A keeps its reservation.
There is no enrollment or recorded pair in the model.

The separate pressure sequence first requires both A and B to be **running**.
Only then can the selected warning transition occur. A exits, its owner
provides terminal evidence, and the scheduler reconciles that exact
reservation. B stays running and C is the queued head. The freed slot
first presents fitting inputs while pressure is still warning. The grant
gate denies C on pressure alone. The pressure-bypass mutant gives the
existing durable grant decision a healthy pressure input while the recorded
state still shows warning. The base evidence then recovers before the
fixture introduces independent stale and missing readings. The stale and missing mutants attempt C's real grant on those
steps. With fresh fitting readings the protected sequence can grant and
spawn C while B keeps running, using the unchanged opt-in capacity of two.

The restart branch also starts while A and B are running. It restores their
two unresolved reservations at C1. After A's evidence settles its
reservation, fresh fitting readings with B still running do not authorize
another grant at C1. The third-grant mutant instead tries C while both
earlier reservations still exist after restart. C's queued phase in this
abstract model stands for demand at the head, including a fresh submission
if the real coordinator restarted. The model makes no claim that a queued
ID left over from the old coordinator is resumed. Re-enabling the opt-in
after a restart is outside this branch.

A disk-only input keeps free space above its floor and below the floor plus
both scratch estimates. The disk mutant admits it by ignoring scratch.
Separate inputs leave every other condition healthy while CPU idle is too
low or paging is too high. The corresponding mutants bypass only that
measurement. Two estimate fixtures remove the incumbent's or the candidate's
class estimate. An empty queue can still grant its first build under either
fixture, but the second grant needs both estimates. The model treats CPU idle as an input. The Rust grant path obtains it from macOS host ticks; a native fixture must verify that wiring.

| Profile matrix rows | Expected TLC outcome |
| --- | --- |
| Safety and timeline safety, Interactive budget, missing incumbent or candidate estimate | Pass |
| First-seen overlap, both running under pressure, elevated pressure, stale and missing with C at a freed slot, C running after fresh evidence, both running after C1 restart, fresh C1 input after A settles | Each intentionally false invariant is violated |
| Stale or missing reading, missing incumbent or candidate estimate, disk scratch omission, CPU, paging or pressure bypass, pressure revocation, third grant | Each selected safety check rejects its mutant |

Solver results for all 23 profile cases remain pending. The model
does not establish actual sensor freshness, estimate quality, physical
resources, command recognition, durable record encoding, or authenticated
replay. The [runtime fault drill](../code-proof/release_faults.py) separately checks slot custody and exact receipt identity. No runtime sync reference
moves with this change.

## Reproduce

Run the lightweight wiring and historical-anchor checks from this directory.

```sh
python3 -B check-profile-source.py
sh -n check-reservations.sh
```

With the [pinned TLC jar and Java 17](reservations.md#rerun), static parsing and
semantic checking use SANY. This step checks the model source without
exploring states or executing configurations.

```sh
"${JAVA:-java}" -Xms8m -Xmx32m -Xss512k -XX:+UseSerialGC -XX:ActiveProcessorCount=1 \
  -cp "$TLA2TOOLS" tla2sany.SANY QueueReservationsProfile.tla
```

The existing [reservation runner](check-reservations.sh) includes the new
matrix for an admitted TLC window.
