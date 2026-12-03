# Recovering an unresolved M2 grant

The bounded model allows automatic release only when the original attempt cannot do any more work. An explicit operator confirmation can also free the slot when the attempt owner is unavailable. That decision can be mistaken. TLC reached a state where B was running while A’s descendants were still active, with A’s operator confirmation in the durable release record.

## Release rules

| Release path | Evidence at the decision |
| --- | --- |
| Exact owner receipt | The owner durably certifies that the covered process group has ended and the grant can never launch again. Fencing an unused grant also qualifies. |
| Verified local reboot | A fresh observation on the same host proves a change from the boot identity persisted with the local grant. The reboot ends work and prevents pending launch from the old boot. |
| Operator confirmation | The coordinator offers attestation for the exact unresolved grant after its owner becomes unavailable. The explicit response must name that grant and the current offer. One durable write records the decision and frees the slot while the grant is still unresolved and the owner is unavailable. |

Loss of contact can leave a live owner and running work. The owner can still save authoritative evidence. Restored contact and coordinator restart retire the active offer. Each replacement offer has a new identity and requires a fresh explicit response. A response still in transit for a retired offer cannot release the same grant under a replacement offer.

Recheck prompts inspection. A timeout, missing PID or caller disconnect may also prompt inspection. Those signals supply neither release evidence nor operator confirmation. An old or wrong-attempt response cannot free the slot. A duplicate received after settlement leaves A’s first release record and outcome intact, including while the slot is free. A crash before confirmation commits can clear a delivered response. A restart after commit recovers the audit with the release.

The outcome is the original authenticated success or failure if recorded, and unknown otherwise. The leader’s result can already be known while its descendants are active. Releasing A leaves its outcome and spent launch authority intact. An authenticated original result recorded later can resolve the unknown outcome. Resubmitting A’s key observes the stored outcome.

## TLC checks

The stable run checks automatic quiescence, the operator decision’s exact grant, current offer and durable provenance, attribution of any overlap, B’s grant retention, authentic outcomes, and one-shot launch. TLC explored **1,653,866 distinct states** and generated **17,798,740 states** in the full stable safety check.

The runner finds the following states by checking deliberately false invariants on the stable model. Each witness must produce its named invariant violation.

| Witness | What TLC reached |
| --- | --- |
| Operator-authorized overlap | A’s leader exits and leaves descendants active. The owner becomes unavailable. The operator confirms A’s offer and B starts while the descendants are still active. |
| Unknown outcome and duplicate response | A’s operator release leaves its outcome unknown. After restart, B takes the slot, the coordinator discards the repeated confirmation for A, and B starts. |
| Unused grant fenced | The owner closes A’s launch path, durably records the exact receipt, and B starts. |
| Verified reboot | A launches. A real reboot ends its work. A fresh boot observation allows B to start while A’s outcome remains unknown. |
| Authentic outcome while held | The owner records the leader’s result while descendants remain active and A still holds the slot. |
| Uncommitted confirmations | Separate traces discard an old attempt’s response while A holds the slot, discard A’s response after contact returns, and clear A’s delivered response on a pre-commit crash. |
| Retired offer and fresh confirmation | The operator confirms A’s first offer before the coordinator receives the response. After the offer is retired, the coordinator discards that response under A’s second offer. An explicit response for the second offer commits the release. |
| Duplicate while the slot is free | The operator releases A. The coordinator discards a repeated response before B takes the free slot. |
| Authenticated result after release | An operator release leaves A’s outcome unknown. The owner later records the original result. |

The runner requires expected failures when Recheck, an unrelated receipt, or an unverified boot authorizes automatic release. Separate mutants let Recheck masquerade as operator input, accept the wrong grant or an older offer under a replacement offer, and accept the last issued offer when contact is available again and that offer has been retired. Further mutants omit or lose the audit, replace the first release record while the slot is free, free B’s slot using A’s confirmation, invent success, or relaunch A on resubmission. Safety witnesses and mutants each exit TLC with status 12.

For progress, B stays queued and runnable with a usable grant when issued. If the coordinator eventually stays up and valid automatic evidence, a matching delivered confirmation, or a committed release remains available, B eventually starts. While an unresolved grant is continuously eligible for a fresh offer within the two-offer bound, the coordinator eventually provides an offer or releases the slot. Weak fairness applies to offering, processing eligible releases, and granting and launching B. Evidence and explicit responses can be unavailable indefinitely.

The progress runs omit ordinary hints, unrelated response targets, and known result values. Those inputs remain covered by full-graph safety. The stable progress check explored **38,046 distinct states** and generated **295,336 states**. Separate progress mutants disable automatic reconciliation, operator reconciliation, and offering. Each produces a temporal violation, exit 13.

## Rerun

Use Java 17 and [TLA+ tools v1.7.4](https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar) (TLC 2.19). The runner checks the JAR’s SHA-256 against the repository’s pinned hash and keeps TLC’s scratch files in a temporary directory. TLC needs a local Java RMI socket even with one worker.

```sh
TLA2TOOLS=/absolute/path/to/tla2tools.jar sh design/recovery-contract/check.sh
```

Set `JAVA` to a Java 17 executable path if needed. The runner prints state counts and action traces for expected witnesses and failures. It exits zero only when all checks match.

## Scope

The model begins with one durable A grant and B waiting for the affected slot. It tracks a foreground local process group, including survivors after the leader exits, and assumes no detached child, external executor, or resurrection after reboot. It covers one real reboot, two offer identities for one grant, representative mismatched evidence, and repeated coordinator crashes. An issued response can be delivered repeatedly, including after restart. The model abstracts B’s lifecycle after launch.

The owner receipt assumes a trustworthy source that can serialize launch with fencing and establish process-group quiescence. The reboot rule assumes a trustworthy, fresh host and boot identity. The model serializes the coordinator’s contact observation and release decision. It allows the original owner to record a late authenticated result on the original boot. The operator audit models the response’s claimed channel, exact grant, and active offer. Establishing who confirmed, what they were shown, how that context binds to the response, and how offer identities stay unique across restart are implementation and UX obligations. Atomic persistence is modeled as one transition. Storage faults and macOS process and boot behavior require executable verification. The [queue proof](../queue-proof/README.md) checks the earlier automatic recovery rules, and the [one-shot launch proof](../launch-proof/README.md) covers launch authority across retries.

Capture retention follows the durable release. [`Scheduler::settle_released`](../../src/scheduler.rs)
checks the receipt before restoring history, both just after recording a verified
reboot and when replay finds a saved release. An exact receipt is adopted before
its captures can expire. A verified reboot with an absent receipt enters the
retention window using its release time and preserves its unknown outcome.
Read, decode, identity, or sync errors defer eviction. An attested grant with an
unresolved owner keeps its captures for possible later adoption. Expiration
preserves the fingerprint, nonce and release provenance. The model covers the
release and outcome rules. The real CLI fixture exercises the history boundary
with synthetic prior-boot metadata and ordinary subsequent jobs.

```sh
cargo test --locked --test m1 verified_reboot_bounds_capture_retention_without_inventing_an_outcome
```

## Live process-group ownership

`OwnedGroup.tla` checks the local process lifecycle behind an owner receipt. It starts after a successful private-group spawn and tracks one leader, one representative foreground helper, one aggregate capture-completion bit, and one possible reuse of the numeric leader PID and process-group ID. The owner can be permanently lost at every stage before release. The former leader may then be reaped independently. An inventory can report empty despite a live helper, or keep the leader owned even with no live helper. An empty report allows the owner to reap.

| Model operation | Executable evidence and implementation obligation |
| --- | --- |
| `ObserveExit` and `ScanAndReap` | [The process-group probe](../code-proof/owned_group.py) observes the same exit twice with `waitid(WNOWAIT)`, then consumes it with one `waitpid`. Keep the owning child handle through a nonconsuming observation. Reap exactly once. |
| `SendTerm` | Use the still-owned, unreaped child as authority for a single TERM attempt, including after observing the leader's exit. The owner serializes the attempt with reaping and records the result whether the kernel accepts the signal or returns an error. The recorded request controls repeat attempts. An independent counter measures attempts. A saved numeric ID confers no authority after reaping or owner loss. The model forces ID reuse, which the process probe does not attempt. |
| `FinishCaptures`, `ScanAndReap`, and `ProbeGroup` | The process-group probe closes both pipes while a live helper still holds the group. Capture completion therefore has a separate gate. Membership scans may guide when to reap. Release requires both completed capture workers and the kernel's conservative signal-zero group lookup returning `ESRCH` after reap. An existing group or `EPERM` keeps the slot held. |
| `LoseOwner` and `Release` | [The launch-window CLI drill](../code-proof/launch_windows.py) verifies that a bare grant keeps the slot blocked after daemon loss, even after the orphan exits. It also verifies that a durable terminal record survives loss of the result reply. Keep those durable boundaries when wiring local release. |

TLC explored 374 distinct states and generated 937 states in the stable run. It checks that TERM has authority, never reaches a foreign group, and occurs at most once. Release requires the retained owner, completed captures, and the original group gone. The runner also requires a reachable stable trace that sends TERM after observing the leader's exit while a live helper keeps the group held, then misses that helper on a later scan, finds the group still present through the post-reap lookup, and releases only after it exits. Separate mutants send TERM after reap, send TERM after owner loss, repeat TERM, and release on a missed scan. The first two must reach a foreign group after ID reuse. The third bypasses the recorded request after a failed TERM and must attempt TERM twice. The last must release with the helper still alive.

In Apple's published macOS 26 XNU source, POSIX `kill(-g, 0)` returns `ESRCH` when lookup of the explicit group finds no nonempty group. When lookup succeeds and iteration finds no eligible member, the POSIX path returns `EPERM`. On macOS 27.0 (26A428) the local process probe observed `EPERM` for the zombie-only group and `ESRCH` after the final reap. [Signal lookup and return codes](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_sig.c#L1600-L1624) · [Group lookup's nonempty reference check](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_proc.c#L2551-L2616) · [Process probe](../code-proof/README.md#owned-process-group-lifetime)

The model assumes a sole reaper and a private group whose covered workload members stay in the group until exit and whose membership excludes unrelated processes. Before kernel-confirmed absence, inventory may miss its one representative helper or withhold an empty report. Once the original group is gone, its workload cannot resume by rejoining a reused number. A reused group can keep the slot held. The positive trace establishes reachability. Actual PID reuse, escaped descendants, nonlocal workloads, and varied permissions to send TERM lie outside the process probe.

The attempt-owner implementation uses `OwnedGroup::cancel` for the authorized TERM attempt, `OwnedGroup::finished` for nonconsuming observation, advisory scan, reap and signal-zero lookup, and `Running::finished` for capture and group completion. The [attempt owner](../../src/execution/attempt_owner.rs) publishes the exact receipt. [`Scheduler::accept_receipt`](../../src/scheduler.rs) writes the durable outcome before clearing the slot. The runtime integration check is `cargo test --locked --test m1 explicit_cancel_`. The helper test holds the next request queued while the exited leader's helper still lives, counts real TERM receipts across repeated CLI cancels, and checks the original exit and retained output through restart. A real empty-scan race and PID reuse are injected in the model only. When this lifecycle changes, verify the operation map and rerun both CLI tests.

## Bounded suspend and reconnect

[RecoverySleep.tla](RecoverySleep.tla) refines the stable automatic path of
`RecoveryContract`. It checks one held attempt A, one waiting successor B
and at most two suspends, including a return to sleep after full wake.
Process and request actions are enabled while awake.
`Suspend` and `FullWake` leave the entire base state unchanged, including boot
identity, the holder, the queue and any saved receipt. A real reboot during
suspension invokes the base `RebootLocalHost` transition, which ends old-boot
work and requires coordinator restart. The full base model continues to check
operator attestation, unrelated messages and other recovery inputs.
DarkWake activity, clock adjustments, and power-loss durability are outside
the protocol refinement.

The checker verifies that every projected step satisfies the base next-state
relation or stutters. All seven base safety rules hold. If the host and
coordinator eventually stay awake and up respectively, and eligible automatic
evidence or a committed release remains available from then on, B eventually
starts under weak fairness for automatic release, grant and launch. The model
makes no progress promise while the host remains asleep or evidence stays
unavailable.

| Pinned TLC check | Result |
| --- | --- |
| Stable projection, safety and progress | 15,725 distinct states, 68,538 generated |
| Same-boot rejoin witness | A runs, the Mac suspends and fully wakes, owner contact is lost and then restored, A's exact receipt settles the slot, then B starts |
| Verified reboot witness | A holds the slot and is running when the Mac suspends. Reboot ends the old boot. After coordinator restart, a verified boot change settles A's slot and B starts while A's result remains unknown |
| Wrong-wake controls | Treating wake as release fails the projected action, admits B before evidence, and can run A and B together |
| Fairness control | Without weak fairness, B can remain granted without starting even after evidence arrives on the awake host |

The shortest wrong-wake counterexample takes five steps. Statechart shows
only the six states on this path because the full graph exceeds its chart
budget. The violation is `WakeCannotCauseOverlap`.

```mermaid
---
title: "Giving away the slot on a same-boot wake can overlap two builds"
---
stateDiagram-v2
  state "Legend" as legend {
    lg0: Breaks WakeCannotCauseOverlap
    lg1: Path to the WakeCannotCauseOverlap bug
  }
  class lg0 breaks
  class lg1 bugPath
  s0: A holds the slot, B is queued
  s1: A is running, B is queued
  s2: Mac asleep, A holds the slot
  s3: Mac awake, A is running with no slot
  s4: B holds the slot while A can still run
  s5: A and B are running together
  [*] --> s0
  s0 --> s1: Start A
  s1 --> s2: Mac sleeps
  s2 --> s3: Same-boot wake wrongly frees A's slot
  s3 --> s4: Grant B without A's receipt
  s4 --> s5: Start B before A has stopped
  classDef breaks fill:#ffecee,stroke:#e72e3b,stroke-width:2.5px,color:#cd2834
  class s0 bugPath
  class s1 bugPath
  class s2 bugPath
  class s3 bugPath
  class s4 bugPath
  class s5 breaks
  class s5 bugPath
```

Regenerate the path in scratch with the pinned JAR and the Statechart
skill's `statechart` command on your path. The mutant exits 1.

```sh
scratch=$(mktemp -d)
cp design/recovery-contract/{RecoveryContract,RecoverySleep}.tla "$scratch/"
cat > "$scratch/wrong-wake.cfg" <<'CFG'
SPECIFICATION Spec
CONSTANT MaxSleeps = 2
CONSTANT FreeOnWake = TRUE
CHECK_DEADLOCK FALSE
INVARIANT WakeCannotCauseOverlap
CFG
statechart "$scratch/RecoverySleep.tla" --config "$scratch/wrong-wake.cfg" \
  --view "$PWD/design/recovery-contract/sleep-view.mjs" --out "$scratch/chart"
```

| Model boundary | Runtime or OS evidence |
| --- | --- |
| `Suspend` and `FullWake` | macOS pauses scheduling and resumes the existing processes. The [hardware drill](../code-proof/README.md#natural-macos-sleep-and-full-wake) corroborates elapsed-vs-uptime gap and full wake with `pmset`. This observation belongs to the test harness. |
| `LoseOwnerContact` and `RestoreOwnerContact` | [`holder::observe`](../../src/scheduler/holder.rs) probes using the request and full nonce. [`Scheduler::refresh_holder`](../../src/scheduler.rs) retains the hold when contact is inconclusive and withdraws its offer when supervision returns. |
| `SaveOwnerReceipt` and `ReleaseAutomatically` | The [owner](../../src/execution/attempt_owner.rs) durably publishes the exact outcome. The scheduler writes the accepted receipt to its record before clearing the hold. Same-key `status` and `wait` can observe this path. |
| `RebootLocalHost` and `InspectBoot` | `server::serve` samples `BootEvidence` on startup. [`verifies_reboot`](../../src/recovery.rs) requires the same host and a different boot-session UUID. Same-boot wake supplies no such evidence. The model abstracts the read as its own action. |
| Early release as a fault | The real [replay-overlap control](../code-proof/attempt-owner-integration.md) removes the same held-slot authorization boundary and observes actual overlap after daemon restart. The same-boot wake mutation is checked in TLC. Production has no wake-triggered grant path to mutate. |

The synthetic power parser, the disposable scheduler SIGSTOP control, and
the boot identity unit test check separate boundaries. None records a natural
suspend and full wake. The hardware gate remains open on the combined build.
