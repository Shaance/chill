# Capacity reservations in the adaptive queue

This model generalizes the [two-job `QueueRecovery` lifecycle](QueueRecovery.tla). It trades the singleton slot for a finite set of reservations and distinguishes durable grant, physical execution, owner contact and authoritative evidence. The original module is a byte-identical refinement oracle. The model and checks have no production callers.

## Policy under the check

- Three FIFO jobs start queued. All eight combinations of known and unfamiliar classes are explored independently at both C=1 and C=2. A known class reserves one unit. An unfamiliar class reserves C and starts only from empty.
- One atomic durable grant adds exactly one head reservation before spawn. A physical launch, running job, disconnected or unverifiable owner, or local exit without adopted evidence all retain that reservation. A reservation can leave the set only when the writer reconciles authoritative terminal or fenced-unspawned evidence. Crash, restart, observation changes and elapsed time convey no execution evidence.
- With zero reservations the conservative fallback can admit one job, although a class that needs C still charges C. Adding overlap requires a fresh healthy observation, a completed cooldown and no held owner. The first start has a missing observation and no cooldown debt, so overlap still requires at least one fresh healthy sample. A warning or scheduler restart resets a two-sample cooldown. Restart also discards the old observation and requires fresh observation in the new scheduler epoch. Distinct fresh healthy observation events decrement the cooldown. Missing or stale observations do not count as healthy or as cooldown progress.
- A downgrade does not evict a running job or drop an existing reservation. It restricts new admissions. The actual reservation capacity still bounds all outstanding grants even during warning or stale observation. The two samples are an ordinal bounded example. The model assumes each healthy observation represents a distinct validated sample from the current epoch and that each restart deliberately starts the full cooldown again, even if the previous sample was healthy. The model does not prescribe a time threshold, age interval, resource entitlement or numeric memory budget.

## Relation to the current queue

| Model operation | Existing lifecycle contract |
| --- | --- |
| `DurablyGrant`, then `Spawn` | One scheduler writer uses `Storage::grant`, which makes the durable ownership record before issuing a single permit. The existing attempt owner requires explicit GO before launch. |
| `FenceUnspawned`, `ProcessExit`, `OwnerProvidesEvidence` | A launch owner can certify the actual outcome or an irrevocably unspent launch path. Process exit alone is not the product's terminal receipt. Exact identity, capture drain, group checks and durable sync are delegated to the existing owner and recovery proofs. |
| `LoseContact`, `CrashScheduler`, `RestartScheduler` | Unresolved durable grants survive control loss. A silent owner and time passing cannot free the grant. The current scheduler already fails closed on unresolved owners. The new model keeps that conservatism for new overlapping admissions. |
| `Reconcile` | The scheduler verifies the exact owner result and persists the settled outcome before removing the hold. The adaptive reservation removal would use that same authority. |
| `ObserveHealthy`, `ObserveWarning`, `LoseFreshness` | Future policy inputs. Real sampler identity, age validation, stability interval and stale transitions are outside this model. |

`RefinesSingleSlot` directly checks the unchanged legacy temporal `Spec` with C=1 after projecting job 1 to A, job 2 to B, and forgetting job 3, observation and contact details. It fixes legacy caller presence and B eligibility to true, hides B's settlement after its grant, and assumes B cannot fence and can only physically spawn while the scheduler is up, matching the older B role. Job 1 retains the legacy in-flight spawn path across scheduler loss. This is a safety refinement on that projection, not refinement of every concrete admission or restart behavior. The current executable abandons ungranted requests at restart. As in the older progress model, a waiting modeled request remains queued and eligible across it by assumption. The operator-assisted recovery exception, verified reboot, pre-commit write errors, actual signal handling and admission telemetry are separate contracts.

## Conditional progress

Weak fairness applies to continuously enabled head grant, reconciliation when authoritative evidence already exists, and launch for a continuously usable permit. A usable permit never fences and eventually stops losing contact. Fairness never supplies receipt evidence, never makes a held owner reconnect, never makes a job exit and never makes headroom appear. The first progress property requires each predecessor eventually to provide authoritative evidence and the scheduler eventually to remain up. Reconciliation and release must follow under weak fairness. The premise does not assume either step happened. The second requires an already-running known first job at C=2, continuously fresh healthy observations after cooldown, and a usable known second grant. That premise continues to hold after the second job acquires its own reservation. A serial-only mutation must violate this property while the first job stays running and the scheduler remains healthy.

The held-owner witness gives the two known jobs enough fresh capacity to overlap. It keeps an already-running first owner held and lets the premise remain true after job 2 takes its own reservation. The stable policy strands job 2 because the held gate disables its grant. The paired `IgnoreHeld` model violates the held gate and satisfies this same progress property. A separate witness holds the first known job running without fresh headroom and without any held owner. Fallback progress from an empty reservation set remains valid even with a missing observation. No source release, overlap rollout or issue closure follows from these bounded checks.

The exit-release mutant updates the logical phase and removes its reservation and hold on physical exit, leaving type, capacity and basic representation coherent. Only authoritative evidence should enable that transition. The stale-cooldown mutant consumes one cooldown unit on a stale observation and violates the independent cooldown-step property. Existing stale-as-healthy, missing-as-healthy and skip-cooldown cases continue to target the admission gate.

## Native bounded results

Java 17 and TLC 2.19 matched all 25 classifications with one worker and a 192 MiB max heap. Early action and invariant violations report the observed search prefix. The exact prefix can depend on search order. Temporal counterexamples report the complete bounded state graph.

| Case | Exit | Generated | Distinct | Observed result |
| --- | ---: | ---: | ---: | --- |
| legacy-safety | 0 | 441 | 120 | Pass |
| legacy-progress | 0 | 441 | 120 | Pass |
| legacy-unfair-progress | 13 | 441 | 120 | Reached `ProgressB` |
| legacy-disconnect-mutant | 12 | 160 | 74 | Reached `NoOverlappingWork` |
| legacy-restart-mutant | 12 | 244 | 97 | Reached `NoOverlappingWork` |
| safe-c1 | 0 | 95,984 | 14,256 | Pass |
| safe-c2 | 0 | 306,848 | 38,448 | Pass |
| refines-c1 | 0 | 58,688 | 8,784 | Pass |
| progress-c1 | 0 | 95,984 | 14,256 | Pass |
| progress-c2 | 0 | 306,848 | 38,448 | Pass |
| drop-held | 12 | 59 | 51 | Reached `ReservationsRepresentUnresolved` |
| skip-head | 12 | 11 | 10 | Reached `FIFO` |
| small-unfamiliar | 12 | 514 | 229 | Reached `UnfamiliarExclusive` |
| stale-healthy | 13 | 355 | 176 | Reached `OverlapNeedsFreshHeadroom` |
| can-overlap | 12 | 2,658 | 778 | Reached `NeverOverlap` |
| missing-healthy | 13 | 60 | 52 | Reached `OverlapNeedsFreshHeadroom` |
| skip-cooldown | 13 | 1,167 | 422 | Reached `OverlapNeedsFreshHeadroom` |
| fair-held-witness | 13 | 306,848 | 38,448 | Reached `ProgressDespiteHeld` |
| fair-no-headroom-witness | 13 | 306,848 | 38,448 | Reached `ProgressDespiteNoHeadroom` |
| serial-only | 13 | 95,984 | 14,256 | Reached `ProgressWithRoom` |
| never-reconcile | 13 | 12,608 | 1,872 | Reached `ProgressAfterPredecessors` |
| ignore-held | 13 | 1,160 | 409 | Reached `HeldBlocksGrant` |
| ignore-held-progress | 0 | 307,448 | 38,448 | Pass |
| release-on-exit | 13 | 305 | 153 | Reached `ReleaseNeedsEvidence` |
| cool-on-stale | 13 | 80 | 61 | Reached `CooldownOnlyFreshSamples` |

- `never-reconcile` left job 1 exited with authoritative evidence, no held owner, and the reservation permanently present. Job 2 remained queued and usable with the scheduler up. The stable C=1 and C=2 progress suites passed on the evidence antecedent.
- The stable held witness stuttered with a running known job 1 held, reservations `{1}`, known job 2 queued, and fresh healthy headroom. `ignore-held` granted the second known job while job 1 was held, which violated `HeldBlocksGrant`. The separate `ignore-held-progress` run passed the same held-progress condition over the full C=2 graph.
- `release-on-exit` removed the only reservation with empty evidence immediately after physical exit. `cool-on-stale` reduced the cooldown from two to one on a stale observation after a warning.
- `safe-c1` and `safe-c2` both checked that restart invalidates the sample and resets cooldown. The restart property directly checks the restart transition.

## Rerun

Use Java 17, `shasum`, and [TLA+ tools v1.7.4 (TLC 2.19)](https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar). From the repository root, set `TLA2TOOLS` to the absolute JAR path and optionally set `JAVA` to the absolute path of the Java 17 executable.

```sh
export TLA2TOOLS=/absolute/path/to/tla2tools.jar
sh design/queue-proof/check-reservations.sh
```

The script checks the JAR SHA-256, runs the 25 cases serially with one worker and a 192 MiB max heap, and removes its temporary logs and TLC state. It reports expected counterexamples as successful checks and fails on an unexpected result. TLC deadlock reporting is disabled to match the checked matrix, which allows stuttering. To inspect a single counterexample in full, run the corresponding configuration from this directory.

```sh
(
cd design/queue-proof
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
"${JAVA:-java}" -Xmx192m -XX:+UseSerialGC -cp "$TLA2TOOLS" tlc2.TLC \
    -workers 1 -deadlock -metadir "$scratch" \
    -config reservation-cases/fair-held-witness.cfg QueueReservations.tla
)
```

The pinned JAR SHA-256 is `936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88`.
The verified module SHA-256 is `3c5fa73c869309a7b1956851eabcf1195a531f729642d49ea7831d61a8aabdb1`.
The existing [legacy oracle](QueueRecovery.tla) SHA-256 is `d46881efb8cc92dbc7d1e28239f1ae36342d9f37c1174024651c8b1e504aeca5`.
