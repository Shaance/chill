# Two build requests across a caller disconnect or scheduler restart

In this two-request abstraction, A holds the single slot until the scheduler records evidence that A has exited or that the executor has irrevocably closed A’s launch path. TLC found that freeing the slot on a caller disconnect or scheduler restart can run both builds at once. B eventually starts if A’s evidence becomes available, the scheduler eventually stays up, B stays queued and eligible, B’s launch permit remains usable, and continuously enabled work eventually runs.

The executable abandons queued requests on restart. A retained key returns its recorded outcome, and an unresolved grant continues to hold the slot until the scheduler reconciles it. The model leaves B submitted across restart to describe progress for an eligible successor. [Executable recovery checks](../code-proof/attempt-owner-integration.md)

This model covers automatic recovery. The [operator-assisted recovery model](../recovery-contract/README.md) also allows an explicit confirmation for an unresolved attempt and shows the overlap possible if that confirmation is mistaken.

## Safety

The stable model checks `NoOverlappingWork` and `BGrantRequiresAResolution`. The first looks at actual execution state. The second checks the durable record and prevents B from receiving a grant while A’s execution outcome is unresolved, even if A never spawned or has already exited. These invariants use neither fairness nor an assumption that evidence will arrive. The model permits repeated crashes and disconnects, including during launch, and permits external evidence to remain missing indefinitely.

| Configuration | TLC result | Distinct states | Generated states |
| --- | --- | ---: | ---: |
| `safety.cfg` | Both invariants hold | 120 | 441 |
| `disconnect-mutant.cfg` | `NoOverlappingWork` fails in 5 actions | 74 at first violation | 160 |
| `restart-mutant.cfg` | `NoOverlappingWork` fails in 6 actions | 97 at first violation | 244 |

The mutant counts show where the single-worker breadth-first checks stopped. Statechart also enumerated each mutant’s complete graph and reached 312 distinct states and 1,292 transitions in each. The initial state counts once in TLC’s generated-state totals.

### Shortest paths to overlap

Both requests are already queued and B is eligible. A’s caller remains disconnected in the first trace. A remains running across the crash and restart in the second. No owner evidence is available anywhere in either trace.

| Mutation | Breadth-first counterexample |
| --- | --- |
| Free on disconnect | `DurablyGrantA` → `SpawnA` → `DisconnectA` → `DurablyGrantB` → `SpawnB` |
| Free on restart | `DurablyGrantA` → `SpawnA` → `CrashScheduler` → `RestartScheduler` → `DurablyGrantB` → `SpawnB` |

The mutations change only whether an event clears A’s slot. The durable grant record and actual execution survive both events. B’s grant already breaks `BGrantRequiresAResolution` in each trace, and its spawn demonstrates the overlap.

## Conditional progress

`ProgressB` says that if the owner eventually provides evidence that A is finished and the scheduler eventually stays up with B continuously eligible, B eventually starts in the model, where it stays submitted and its permit remains usable. `FairSpec` gives weak fairness to `ReconcileA`, `DurablyGrantB` and `SpawnB`. An action that stays enabled must eventually run. There is no fairness assumption that makes the owner provide evidence or that requires A to finish. B may remain queued indefinitely when the owner cannot establish what happened to A.

| Configuration | TLC result | Distinct states | Generated states |
| --- | --- | ---: | ---: |
| `progress.cfg` | Conditional progress holds | 120 | 441 |
| `unfair-progress.cfg` | Conditional progress fails without fairness | 120 | 441 |

In the failing run A exits and the owner supplies evidence. The scheduler records that evidence and grants B the slot. The system then stutters forever with the scheduler up, B eligible, and B unspawned. That trace meets the two stated prerequisites and demonstrates why the weak-fairness premise matters.

## Model boundary

The model starts with two queued requests and one slot. A receives the first grant. B stays submitted, its eligibility may change, and the model stops tracking capacity after B’s grant because there is no third request. A’s acknowledgement is abstracted away, so A’s grant stays unresolved until reconciliation. B is the waiting-request role. Its progress premise assumes its executor can still use its single grant once the scheduler stays up. In a real run where B’s own grant becomes ambiguous, B takes the unresolved-request role and may need fresh external evidence.

`DurablyGrantA` and `DurablyGrantB` represent atomic commits by one coordinator writer. `SpawnA` is a separate OS effect that can already be in flight when the scheduler goes down. The model gives each request one opportunity to spawn. It assumes sound external evidence tied to the request. That evidence can establish either a final exit or a pre-launch cancellation that prevents any late spawn. `FenceUnspawnedA` and `SpawnA` are mutually exclusive at the owner. `OwnerProvidesEvidenceA` makes the evidence recoverable across restart, and `ReconcileA` atomically records resolution and releases A’s slot. Caller presence, scheduler uptime and elapsed time supply no evidence of execution or exit.

This bounded check covers competing admission and conditional progress. The [runtime fault checks](../code-proof/README.md) exercise the launch cuts, storage boundaries, process-group completion and authoritative restart recovery. The [one-shot induction](../launch-proof/README.md) covers the separate per-key grant obligation.

## Explicit cancellation before grant

[QueuedCancellation.tla](QueuedCancellation.tla) starts with one accepted request and explores both orderings of the scheduler’s grant and explicit cancellation. A committed cancellation is terminal across daemon restart and same-ID, same-invocation retry. The request cannot receive a grant or spawn. If the grant commits first, cancellation leaves the grant and its launch authority intact.

| Step | Implementation operation |
| --- | --- |
| `Grant` | `Scheduler::advance` takes the waiting job and `Storage::grant` persists its grant before returning a `SpawnPermit`. |
| `Cancel` | `Scheduler::cancel` handles the explicit request in the same serialized loop, withdraws the waiting entry and confirms `Phase::Cancelled` after the durable write. |
| `Spawn` | `attempt_owner::start` takes the permit, `Ready::go` consumes the private channel, and the owner reaches `Running::launch` only after GO. The model records whether a process ever started. |
| `Crash` and `Restart` | A lost daemon discards live launch authority. `Scheduler::replay` preserves a terminal cancellation, abandons any still-queued record and fences any unresolved grant. |
| `Retry` and `CancelWithoutCommit` | Matching resubmission uses the existing record. Cancellation of the same terminal job reads that result, and cancellation after grant leaves the record untouched. |

| Configuration | TLC result | Distinct states | Shortest counterexample |
| --- | --- | ---: | --- |
| `cancellation-safe.cfg` | All three invariants hold | 11 | |
| `cancellation-late-mutant.cfg` | `GrantAndCancelAreExclusive` fails | 5 at first violation | `Grant` → `Cancel` |
| `cancellation-retry-mutant.cfg` | `CancelledNeverSpawns` fails | 15 at first violation | `Cancel` → `Retry` → `Grant` → `Spawn` |

The model treats successful durable writes as atomic, collapses later outcomes of granted work into the grant-won state, and assumes the job record is retained. It abstracts replies to reads without state changes. The real CLI must verify reply values, restart readback, that a cancelled command produces no launch marker, and that a late cancel leaves the original process running. Partial filesystem writes and running-job cancellation are outside the model.

The runtime withdraws a request before attempting the write. If the write fails, that daemon reports `cancellation-pending` until another explicit cancellation completes a fresh durable write. Restart abandons a surviving queued record. If the cancelled replacement survived, replay makes it durable before serving clients. Either restart outcome leaves the original command without launch authority.

## Rerun

Use Java 17 and [TLA+ tools v1.7.4 (TLC 2.19)](https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar). The checked JAR’s SHA-256 is `936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88`. From this directory, pass the absolute JAR path. If needed, set `JAVA` to the full path to the Java 17 executable.

```sh
TLA2TOOLS="$PWD/tla2tools.jar" sh check.sh
```

The runner checks all eight configurations with one worker. It prints each count, shows the relevant TLC transcript on unexpected results, and deletes its temporary workspace on exit. TLC 2.19 uses a local Java RMI listening socket even with one worker. Run it where local socket creation is permitted.

The recorded reports and Mermaid diagrams cover [stable safety](results/safety.md) ([diagram](results/safety.mmd)), [release on disconnect](results/disconnect-mutant.md) ([diagram](results/disconnect-mutant.mmd)), and [release on restart](results/restart-mutant.md) ([diagram](results/restart-mutant.mmd)). To regenerate the stable chart, run `statechart QueueRecovery.tla --config safety.cfg --view view.mjs --out "$(mktemp -d)/safety"`. Use the corresponding configuration and a fresh output directory for each mutant. Statechart exits 1 for those invariant failures. The charts group transitions that leave the displayed state unchanged.

## Adaptive reservations

The [bounded reservation model](reservations.md) extends this recovery model to capacities of one and two, with a direct check against the original single-slot behavior.
