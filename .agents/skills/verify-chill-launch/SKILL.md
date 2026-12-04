---
name: verify-chill-launch
description: Verify the one-shot launch grant, retry identity, and restart fence when changing request storage, admission, execution, or recovery in Chill.
---

# Verify Chill launch safety

A request ID may launch once. A durable grant without a final outcome protects the single slot across caller loss and daemon restart. Automatic admission requires evidence that the original attempt is settled. An explicit current operator confirmation can release an unresolved hold and carries its own durable provenance.

## Check the real binary

Run from the repository root on macOS using the Rust toolchain supported by `Cargo.toml` and Python 3. The probe creates a private temporary state directory and uses a local Unix socket. It starts no real builds.

```sh
cargo build --locked
python3 design/code-proof/probe.py target/debug/chill
```

The probe first checks that a duplicate workload records its start even while blocked by A’s lock. It then kills the waiting client, scheduler and fixture owner while A holds the lock. After restart it checks the persisted grant and request identity. A previously queued request becomes `abandoned`, and a fresh B is rejected while A is live and after it finishes independently. Before removing the fixture, the probe checks that only one A invocation recorded a start. The workload has a fixed deadline and creates no descendants.

## Check that the probe can fail

Run the same mutation check as the macOS workflow. The script copies the current Rust source into a temporary directory, applies the saved mutant to clear the blocker when `Scheduler::replay` restores an unresolved holder, and runs the probe against that binary.

```sh
sh design/code-proof/check-mutant.sh
```

The script requires the mutant probe to exit 1 and report exactly `RuntimeError: fresh B started beside unresolved A; B observed overlap`. An independent lock shows A was still running when B started. Failure to apply the patch or build the binary fails the check. The script reverses the patch, rebuilds, requires the restored probe to pass, and removes the temporary checkout.

## Check the design models

For changes to manual release, review the [recovery contract](../../../design/recovery-contract/README.md) and run its checker. Check that a stale confirmation cannot release a later build, that an unverified automatic release fails the model, and that a mistaken manual confirmation can lead to overlap without retrying the old build. Compare them with `Scheduler::release` and the durable decision, stale offer and late receipt CLI fixtures.

For changes to running cancellation or releasing a live owner's slot, run the same recovery-contract checker. The [owned group model](../../../design/recovery-contract/README.md#live-process-group-ownership) checks one TERM while the original child is still owned and unreaped. It also checks that losing the owner or consuming the child cannot authorize TERM by numeric group ID, and that completed captures and a conservative group lookup gate release even when a membership scan misses a live helper. Run `python3 -u design/code-proof/owned_group.py` for the OS boundary. Require the real CLI to preserve the slot while a helper outlives the leader and both capture pipes close. Compare the model steps to the current Rust lifecycle before relying on those checks.

Follow `design/launch-proof/README.md` for the one-shot inductive and retry checks and `design/queue-proof/README.md` for safety and conditional progress. If available, use `/statechart` to interpret each TLA+ result and its shortest counterexample. The checked-in proof instructions and TLC output also show the relevant traces. The models cover their stated transitions and assumptions. Treat a real CLI counterexample as an implementation finding even when the abstract model passes. If a model trace cannot occur through the real entry point, investigate the step-to-code mapping before changing either check.

For changes to the private attempt-owner handoff or receipt, run `python -B design/launch-proof/check.py` with the pinned Z3 environment and `cargo test --locked --test attempt_owner owner_receipt` on macOS. The [handoff refinement](../../../design/launch-proof/README.md#private-attempt-owner-handoff) checks one physical start per durable grant, GO consumption on the original private channel, pre-GO EOF, and exact receipt identity. Its implementation mapping covers the current owner entry and Scheduler adoption. For the normal scheduler path, run `python3 -B design/code-proof/launch_windows.py target/debug/chill`. Require an exact pre-GO receipt with zero starts, a held slot after post-GO owner loss with no receipt, original output after a lost result reply, and lock-observed overlap under the replay mutant. Run the `scheduler_restart_rejoins_owner_and_replays_noisy_output_and_term` integration test for scheduler loss with a surviving owner. Its accepted receipt must preserve both output prefixes and the real result.

For changes to queued cancellation, run `TLA2TOOLS=/absolute/path/to/tla2tools.jar sh design/queue-proof/check.sh`. The cancellation model must preserve the terminal record across restart and same-ID retry. Its negative controls must catch a late cancellation after grant and a retry that reopens a cancelled request. Check the real CLI for both race outcomes, the persisted terminal result after restart, and whether the cancelled workload ever starts. The model assumes atomic durable writes. Run `python3 design/code-proof/cancellation_faults.py` after `cargo build --locked`. It builds a disposable runtime copy and injects errors before rename and after rename but before directory sync. Check that a failed cancellation withdraws the request, explicit retry makes a fresh write, and restart never restores launch authority for that ID.

For changes to the service admission preference, run `python3 -B design/code-proof/admission_pause.py target/debug/chill` after `cargo build --locked`. Require a racing fresh submission to leave no job record, accepted work to drain while paused, and admission to stay closed if a write cannot be confirmed. The ignore-admission mutation must create a fresh job record in paused mode. See the [admission invariant and fixture mapping](../../../design/code-proof/admission-pause.md).

For suspend/reconnect changes, the same recovery-contract checker runs the [sleep refinement](../../../design/recovery-contract/README.md#bounded-suspend-and-reconnect). Require preserved capacity and boot identity on full wake, a same-boot owner rejoin and receipt before the successor, a separate verified reboot witness, and failures when wake releases the slot or fairness is removed. Run the synthetic clock/parser and disposable SIGSTOP controls as documented in [the natural Mac procedure](../../../design/code-proof/README.md#natural-macos-sleep-and-full-wake). A natural test must corroborate host sleep and full wake independently before admitting hardware evidence.

## Coverage and rechecks

When changing overlap limits, follow the [resource arithmetic map](../../../design/code-proof/resource-arithmetic.md) for the inclusive CPU and paging comparisons and the checked memory, scratch and disk bounds. Its Z3 checks and intentional faults cover the integer arithmetic. The listed Rust tests exercise the production decision path. Advice projection and scheduler custody have separate tests.

The verified launch and recovery boundaries are recorded in the [operation map](../../../design/code-proof/README.md), which follows the caller and sole scheduler, `Storage::grant`, the private READY/GO handoff, `Running::{launch, finished}`, `OwnedGroup`, and `Scheduler::{replay, refresh_holder, accept_receipt, release}`. The bounded model gates state their separate caller, group, offer, and suspend bounds. Physical sleep, reboot, and power loss require separate evidence. When covered behavior changes, update the operation map and run the relevant stable checks, fault controls and restored executable checks listed here. If available, use `/maintain-formal-verification-skill` to guide that work.
