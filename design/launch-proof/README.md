# Can a lost acknowledgement start a build twice?

The original checks exercise the durable launch grant. The owner handoff proof refines the steps between the grant and the physical start. The caller retains one key for the lifetime of a logical request. One writer durably records that key as spent before handing a single consumable permit to the executor.

| Check | Result |
|---|---|
| [Z3 inductive safety proof](check.py) | For an arbitrary fixed key, every finite sequence of the modeled grant, spawn, crash, and stable-key retry transitions has at most one grant and at most one spawn. Initialization, each transition and the implication to safety were checked over mathematical integers. [Solver transcript](result.txt) |
| [TLA+ retry model](LaunchRetry.tla) using a retained caller key | The Statechart skill ran TLC 2.19 and explored 10 reachable states and 12 transitions. The one-logical-request model found no duplicate launch. [Statechart and result](stable-statechart.md) |
| TLA+ retry model using a fresh key after disconnect | TLC found a six-step path to a duplicate: record grant, spawn, lose acknowledgement, retry with new key, record another grant, spawn again. [Counterexample and statechart](broken-statechart.md) |

The SMT negative control covers a second bug: granting again for an already spent key. It reaches two modeled spawns. The TLA+ result instead checks what happens when the caller changes identities. The checks are complementary models of one design boundary.

## Why the inductive proof works

The grant count must equal the durable spent bit (zero or one). The number of modeled spawns plus the live permit, if any, cannot exceed that count. Z3 checks that the initial state satisfies this invariant, that every allowed transition preserves it, and that the invariant rules out two spawns. There is no cutoff on the integer counters or the execution length. Extending the reasoning to many keys assumes different keys cannot alter each other's per-request state.

## Assumptions a real implementation must earn

- Retries retain their logical key. A deliberate second build receives a new key. A spent key survives restart and remains durable throughout its valid retry period.
- A serialized grant creates at most one executor permit. A copied permit or an external executor that can use one permit twice is outside the proof.
- An OS spawn and a durable acknowledgement are separate effects. A crash can destroy a permit before spawn and leave zero executions. A lost acknowledgement can leave an unknown outcome. The audit, cancellation, fairness and eventual resolution still need verification.
- The [executable launch checks](../code-proof/README.md) stress the storage and process boundaries around spawn. The abstract checks rely on successful file and directory sync and a sole serialized grant issuer.

## Reproduce independently

Run this from any directory. Set `source_dir` to the absolute path of a checkout or unpacked source snapshot. You need Python 3 with `venv`, Java 17, `curl`, `shasum` and access to the public PyPI and TLA+ release downloads. TLC needs a local Java RMI socket even with one worker. The checks use a disposable environment and copies of the models.

```sh
(
    set -eu
    source_dir=/absolute/path/to/chill
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' 0
    trap 'exit 1' HUP INT TERM

    for suite in launch-proof queue-proof recovery-contract; do
        cp -R "$source_dir/design/$suite" "$scratch/$suite"
    done

    python3 -m venv "$scratch/venv"
    solver="$scratch/venv/bin/python"
    "$solver" -m pip --isolated install --index-url https://pypi.org/simple z3-solver==4.13.4.0

    jar="$scratch/tla2tools.jar"
    curl -q --fail --silent --show-error --location --output "$jar" \
        https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
    printf '%s  %s\n' 936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88 "$jar" |
        shasum -a 256 -c

    (
        cd "$scratch/launch-proof"
        "$solver" -B check.py
        java -cp "$jar" tlc2.TLC -workers 1 -metadir "$scratch/stable" -config stable.cfg LaunchRetry.tla

        fresh_exit=0
        java -cp "$jar" tlc2.TLC -workers 1 -metadir "$scratch/fresh" -config fresh-key.cfg LaunchRetry.tla \
            > "$scratch/fresh.log" 2>&1 || fresh_exit=$?
        cat "$scratch/fresh.log"
        test "$fresh_exit" -eq 12
        grep -F 'Invariant AtMostOneLaunch is violated' "$scratch/fresh.log"
    )
    TLA2TOOLS="$jar" sh "$scratch/queue-proof/check.sh"
    TLA2TOOLS="$jar" sh "$scratch/recovery-contract/check.sh"
)
```

`check.py` runs both the one-shot induction and the attempt-owner handoff checks. The stable launch model passes. The fresh-key model must violate `AtMostOneLaunch` with TLC exit 12. The outer recipe succeeds when that failure and the other modeled witnesses match their expectations. The launch model's stuttering terminal step prevents a deadlock warning. It establishes no liveness guarantee.

The optional Statechart skill can regenerate the diagrams. Run `statechart LaunchRetry.tla --config stable.cfg --view view.mjs --out stable` from this directory, or use `fresh-key.cfg` and another output directory for the counterexample. Each chart coalesces steps that leave the displayed state unchanged.

## Private attempt-owner handoff

[The handoff refinement](owner_handoff.py) keeps the original one-start promise for an arbitrary fixed durable grant. Z3 checks that the initial state satisfies the certificate, each modeled transition preserves it, and the certificate implies the safety claims over mathematical integers. The start count measures workload executions independently of the private channel and the owner phase. Neither retry nor status can restore the permit or reopen the channel.

| Transition | Corresponding Rust operation |
| --- | --- |
| Grant and transfer | `Storage::grant` writes the durable grant before returning its move-only `SpawnPermit`. `attempt_owner::start` consumes the permit and sends identity and invocation over a private socket pair. |
| Claim and READY | The owner checks the durable grant, exclusively creates the directory keyed by request ID, syncs the root and binds its control socket. It validates the invocation before publishing READY. Failure before the owner reserves its handoff may leave no receipt. The proof assumes the directory stays claimed and that the state directory and its cooperating writers are trusted. The issuer supplies the invocation for that grant. |
| GO or pre-GO EOF | `Ready::go(self)` sends one byte on the private endpoint. `send_ready` requires the actual GO byte before launching. Closing the endpoint before GO yields `NotLaunched` when the initialized owner can publish the receipt. Closing it after a GO is queued cannot retract that byte. A failed GO write or a missing receipt after owner loss does not establish a safe negative result. |
| Original outcome and streams | `Running::launch` is reached after GO. A definite spawn rejection and a successfully started workload are separate branches. For a started build, `Running::finished` requires confirmed capture drain and group absence. The owner publishes the actual outcome and both stream manifests in one receipt. The proof treats this tuple as an opaque value and depends on the [group-lifetime model](../recovery-contract/README.md#live-process-group-ownership) and process tests for its meaning. |
| Receipt read and retry | `Identity::read_receipt` compares full request ID and nonce and syncs the receipt directory before returning the result. The model treats publication as durable and tests both mismatches independently. Normal control exchanges serve status or cancel after the handoff. They carry no launch message, and a short socket name is only a locator. |

The bounded queries use explicit traces of up to 16 transitions, independent of the induction. The stable witnesses show a pre-GO EOF receipt with zero starts, zero and one starts both remaining possible after a GO write and owner loss without a receipt, a queued GO reaching the owner after issuer loss, a definite spawn rejection reported after GO, and an exact receipt returning the original outcome and both streams' evidence after owner loss. Stable mismatch and replay traces are unsatisfiable. The exclusive directory blocks a contender even if a private channel were separately reconstructed. The named negative controls are satisfiable and produce these violations.

| Mutation | Reachable violation |
| --- | --- |
| Treat pre-GO EOF as GO | `StartRequiresGO`. A workload starts although the GO byte was never received. |
| Reconstruct authority and bypass the exclusive directory | `AtMostOnePhysicalStart`. After one start and owner loss, a synthetic private channel bypasses the spent permit and incorrectly reuses the claimed directory. A second GO produces a second physical start. |
| Compare the ID and ignore the nonce | `ExactReceiptIdentity`. A reader accepts an original outcome under a different nonce for the same ID. |
| Remember an explicitly rejected pending cancel | `NoDeferredTerm`. After a physical start, an authenticated cancel receives a pending refusal. The owner joins the launch worker and attempts TERM without a fresh Running cancel. |

### Launch worker and pending cancellation

The launch worker may have created a physical child before the owner's main thread joins and can use its child capability. The model separates physical start from join. It permits an authenticated pending refusal on either side of physical start until join. The stable transition leaves cancellation unchanged. A fresh authenticated cancel in Running can reach the existing TERM path. The verifier checks that a TERM attempt implies a Running cancel, and reaches the opposite outcome when the pending refusal is latched. The group-lifetime proof still covers the pinned-child and single-attempt guards. Loss after physical start and before join can leave one start with no receipt. It cannot manufacture a pre-GO refusal or a completed result.

While the launch worker is unjoined, the owner answers only over the existing private READY/GO stream, with full identity and a bounded response. `exchange` returns `OwnerPending`, so the owner never accepts from the nonce listener while spawn is in flight. A scheduler that did not perform this handoff has no private startup endpoint. It probes the nonce listener using the existing recovery rules. After the worker completes, the old private endpoint closes and control moves to the nonce listener. `client::cancel` reports that explicit refusal. A request can also be handled after join and receive the Running reply. The model does not constrain the moment a request reaches the owner or resolve an ambiguous transport failure. The executable checks must show that a definite pending refusal yields zero later TERM without a retry, a fresh Running cancel delivers one TERM, and a genuine owner loss stays held. They can measure responsiveness in a controlled hold. The solver establishes neither wall-clock bounds nor scheduling fairness. Responsiveness depends on a schedulable owner loop and working control I/O, and advancing beyond launch depends on finite spawn.

Run the pinned Z3 check above. For the [real owner boundaries](../code-proof/README.md#private-attempt-owner-w1w3), run `cargo test --locked --test attempt_owner owner_receipt` from the repository root. The fixture uses the actual owner binary entry with a private fixture issuer. It counts zero starts after pre-GO launcher loss, one actual start and exact noisy-output prefixes after post-GO launcher loss, and an absent receipt after owner loss. It rejects a stale nonce that shares the short socket locator. The query that delivers a buffered GO after issuer loss exercises a distinct modeled race. The post-GO fixture kills the issuer after the workload has started.

The [normal owner integration checks](../code-proof/attempt-owner-integration.md) exercise `Storage::grant` persisting the nonce before `Scheduler::advance` calls `start`, and `Scheduler::replay` reading exact receipts without recovering launch authority. The executable cuts check durable adoption, retained output and unresolved slot behavior through the CLI. The inductive proof assumes those durable storage boundaries and establishes safety for a single grant. Host reboot, physical power loss and eventual receipt availability require separate evidence.

## Two pending release decisions

The [pair reservation model](../queue-proof/QueueReservationsPair.tla)
inherits an atomic `Reconcile(j)`. The existing [release fault drill](../code-proof/release_faults.py)
exercises two exact pending markers and recovery through the executable. The
[two-intent check](pair_release_intent.smt2) starts with A and B already held
and tests the earlier cut where both release decisions can still be pending.

The check keeps three facts separate for each job: an exact durable pending
intent, a terminal decision that can be absent, visible or durable, and the
held slot. Terminal decision authority can come from an authenticated operator
attestation even if the execution result is unknown. A pending marker or a
visible rename by itself cannot release the slot. The crash has one cut and
retains each visible decision or drops it independently. Replay preserves the
held slots and pending intents. Confirming a surviving visible decision means
making that exact decision durable before retiring its slot.

The witness begins B then A, crashes with both pending and held, replays,
confirms and retires A while B is still held and pending, then settles B. Depth
10 covers two jobs, one crash and one symbolic stale attempt tag. P1 guards
decision durability before freeing or discarding an intent at confirmation.
P2 follows pending B across A's operations, crash and replay. P3 lets a legacy
scalar affect only the exact retained attempt with a durable decision. Missing,
stale, corrupt or mixed data grants no authority. The check classifies scalar
inputs symbolically. It does not exercise parsing or a storage format.

Run from the repository root with the CLI from the pinned
`z3-solver==4.13.4.0` distribution. Set `z3_cli` to that executable.

```sh
python3 -B design/launch-proof/check-pair-release-intent.py "$z3_cli"
```

The three stable counterexample queries must be unsatisfiable. The positive
witness and four deliberately corrupted transitions must be satisfiable.
The checker requires the exact case labels and results, an empty diagnostic
stream, and a successful solver exit.
Corruptions overwrite pending B on A's begin, clear pending B on A's
retirement, clear A's intent before durability, or apply A's scalar to B. The
first three carry the damage through a crash and replay.

This is a bounded design check for two simultaneously pending releases.
It does not establish that the seed is reachable from an arbitrary earlier runtime state, distinguish storage formats, or prescribe
whether a future implementation should serialize writes.
