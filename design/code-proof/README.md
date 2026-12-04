# Launch proof and executable checks

In the original single-slot replay drill for M1, a hard daemon kill left A's grant on disk and its execution alive. The restarted coordinator returned `launch-unknown`, preserved A's stable key, and rejected a new B. A mutant that cleared the blocker at the end of `Scheduler::replay` let B run and observe that A was still holding its workload lock. [Recorded results](results.txt)

Run the clean, mutant, and restored checks using [the repository verification skill](../../.agents/skills/verify-chill-launch/SKILL.md).

## Proof operations in the Rust candidate

| Proof operation | Rust implementation and required assumption |
| --- | --- |
| Retain a logical request identity | [`client::submit`](../../src/client.rs) accepts a caller-provided ID or creates and syncs a temporary key file, installs it without overwriting an existing key, then syncs the parent directory before sending. [`Scheduler::submit`](../../src/scheduler.rs) returns existing state to the same key and invocation fingerprint without enqueuing. The same key with a different invocation is rejected. [`History::trim`](../../src/history.rs) drops old audit and output while retaining the record and fingerprint. The caller must reuse the ID, and the state directory and its records must survive. |
| Give one writer authority | [`server::serve`](../../src/server.rs) canonicalizes the state path, takes [`Storage::lock`](../../src/storage.rs) on the directory, runs replay, and binds the socket. One [`Scheduler::run`](../../src/scheduler.rs) loop owns the grant. Connection workers send it messages. A request-local error returns to that caller while the scheduler continues to own active work. The claim applies to one intact state directory managed by the cooperating daemon. |
| Commit before exposing the permit | `Scheduler::submit` writes `Queued` before adding it to the live queue. If rename succeeded and the directory sync failed, a later lookup of the leftover record reports `acceptance-unknown` and the invocation remains outside the live queue. [`Scheduler::advance`](../../src/scheduler.rs) removes the next invocation from that queue and calls [`Storage::grant`](../../src/storage.rs). [`storage::replace`](../../src/storage.rs) writes a same-directory temporary file, syncs it with `sync_all`, persists it by rename, and syncs the directory. Only a successful write produces the opaque, non-copyable `SpawnPermit`. `grant` relies on the scheduler's queue discipline for freshness. The proof assumes durable file and directory writes. |
| Spawn once, with possible uncertainty | `Scheduler::advance` passes the move-only grant to [`attempt_owner::start`](../../src/execution/attempt_owner.rs). Outer startup errors precede transmission of the private identity and invocation, so the scheduler can durably settle them as `SpawnFailed`. The owner validates the durable nonce, reserves one directory, and prepares the captures before READY. `Ready::go` consumes the private endpoint. The owner requires GO before launching the workload once. Uncertain handoff or owner loss can leave a grant with no receipt. Restart reconstructs no permit. |
| Commit a result and admit the next request | [`Running::finished`](../../src/execution.rs) requires completed captures, a reaped leader, and process-group absence. The owner writes the original outcome and both capture manifests. [`Scheduler::accept_receipt`](../../src/scheduler.rs) persists the exact receipt's result before dropping the hold. |
| Observe leader exit while retaining ownership | [`owned_group.py`](owned_group.py) maps a private group to `posix_spawn(setpgroup=0)`, repeatable exit observation to `waitid(WNOWAIT)`, and consuming the child identity to one `waitpid`. [`OwnedGroup::finished`](../../src/execution/owned_group.rs) observes without reaping and checks group absence after reap. |
| Fence an unknown launch across restart | [`Scheduler::replay`](../../src/scheduler.rs) abandons queued requests and rejects conflicting unresolved grants. A valid pair with an exact grant-time link may drain after restart at capacity one. It can read the exact owner receipt, rejoin the owner, apply verified reboot evidence, or keep the slot held. An unavailable owner reports `cannot_verify` for a nonce-bearing grant and blocks fresh submissions until durable evidence or an operator release. |

## Historical M1 result

The M1 probe recorded each A invocation before it could block on the workload lock. Its duplicate control observed both starts while the first still held the lock. The restart check killed the client and scheduler while A was running. It used the same key after restart and counted one A start after A finished. The queued request reopened as abandoned, so the competing attempt in the mutant came from a fresh key. B observed actual overlap by checking A’s lock.

An earlier refactor moved replay and terminal persistence from `History` into `Scheduler`. The saved mutation targets the new owner. The merged M1 revision has the same Rust production source and updated test fixtures. The abstract checks reran with their original bounds.

`sync_all` and same-directory rename were traced in the source. This historical run read the durable record across daemon death on a still-running Mac. The launch-window and storage-fault checks below exercise separate cut points. Physical power loss and work that escapes the original process group lie outside this evidence.

M1 never consumes external completion evidence to clear an unknown grant. It keeps blocking even after A really exits. Post-restart queue continuation, running-job cancellation, authoritative evidence tied to the request, audited recovery and conditional progress are open M2 work. The eventual-start result in the queue model applies under its fairness and recovery assumptions and has no corresponding post-crash Rust path at this revision.


## Release storage faults and startup recovery

After `cargo build --locked`, run `python3 -B design/code-proof/release_faults.py target/debug/chill`. The drill injects file-sync errors, errors on both sides of intent and decision rename, and a failed intent unlink. Passive observation preserves the record and offer. It checks that all 16 results retain output after an audit-less release and that clean startup replays a release with its inode unchanged even when job-record writes fail.

Storage syncs an exact marker in `release-intents/<job-id>` before attempting a new decision. The job record carries the release decision and the marker binds its job ID and nonce. An intent rename that returned an error requires a fresh write. The scheduler can free that hold and unlink its marker only after the exact decision is durable. Failed cleanup leaves a stale marker for that job without preventing another job from recording its own intent.

Before listening, startup validates the complete grant and marker image. It repairs only a matching decision and refuses to listen if confirmation fails. A pending marker with just a bare grant keeps the hold and requires a fresh offer. The legacy scalar `release-intent` migrates to its exact per-job marker. Startup syncs that marker and its parent before removing and syncing the old scalar. Matching migration records may coexist. Malformed, unmatched or contradictory markers are preserved and fail closed. These checks cover injected I/O errors and process restarts on host-local storage. Physical power loss is outside their coverage.

`Storage::grant` saves the startup boot evidence with the one-shot grant. `Scheduler::replay` compares a fresh OS sample with that exact record before releasing for reboot. The scheduler's Rust test injects same boot, changed boot on another host, absent current evidence, a legacy grant, and a grant with a surviving intent but no decision. A changed boot on the original host opens capacity when there is no interrupted intent for that grant. This exercises the storage decision with synthetic evidence. Physical reboot and power loss are separate gates.

The current [release fault drill](release_faults.py) restarts the fixture, rejects an old offer, and checks that retrying an acknowledged release cannot clear B's hold. The [late-receipt integration test](../../tests/m1.rs) suspends only its fixture owner, uses `unsupervisable_owner_offer_is_withdrawn_and_late_receipt_preserves_release` to check both retired offers, and verifies that late A preserves its saved decision while B's grant stays unchanged.

The same drill checks that the supplied uninstrumented binary migrates a legacy marker while preserving its hold and record. It checks that the binary's digest is unchanged across the run. The scratch-only variation permits two grants, alongside the production capacity of one. It queues distinct jobs through the CLI, pins both real fixture owners, injects simultaneous pending releases, and restarts at before-rename, visible-decision, and post-sync cleanup cuts. It checks exact bytes across refusal of two unmarked grants, legacy migration and malformed identity controls. The uninstrumented capacity-one binary rejoins both exact owners on the unchanged linked image and leaves a fresh third job queued. The drill then replays original captures from both owners. A scratch mutant that overwrites B's marker while writing A must fail the coexistence assertion. The normal build exposes no capacity setting.

[The two-intent model](../launch-proof/pair_release_intent.smt2) explores two already-held jobs through ten transitions and one crash. It motivated the independent marker cuts. The executable fault drill is the implementation check, with runtime results recorded separately.

In a disposable copy, replace `hold.offer.as_deref() == Some(&offer)` in `Scheduler::release` with `hold.offer.is_some()`. Run `cargo test --locked --test m1 unsupervisable_owner_offer_is_withdrawn_and_late_receipt_preserves_release`. The pre-restart offer now succeeds where the test requires exit 1. Remove host equality from `BootEvidence::verifies_reboot` and run `cargo test --locked replay_releases_only_a_verified_new_boot_of_the_original_host`. The changed boot on another host now releases the slot where the test requires a hold.

## Cancellation storage faults

After `cargo build --locked`, run `python3 design/code-proof/cancellation_faults.py` on macOS. The drill builds a disposable copy of the Rust binary with a targeted error immediately before the cancellation record is renamed or immediately afterward, before directory sync. It exercises a live retry and a daemon kill at each boundary through the ordinary CLI.

While the daemon survives, the withdrawn build stays pending, its queued successor runs, and the active build keeps both streams and its exit code. A retry repeats the write. After a daemon kill, the old queued record reopens as abandoned and a visible cancellation reopens as cancelled. The drill checks that the target created neither a launch marker nor output files. A separate abrupt exit before rename leaves a real temporary record. Replay removes it and abandons the target. This tests injected I/O errors and process death on a running host. Physical power loss requires separate evidence.

## Owned process group lifetime

Run `python3 -u design/code-proof/owned_group.py`. The same command runs in the existing `macos-15` and `ubuntu-latest` jobs. It requires a Python build with `os.waitid` (macOS support starts at Python 3.13) and permission to query the probe's group with signal zero. [Python `os.waitid` documentation](https://docs.python.org/3/library/os.html#os.waitid)

On macOS 27.0 (26A428), arm64, Python 3.15.0, both `waitid(P_PID, WEXITED | WNOHANG | WNOWAIT)` calls returned the same leader exit record. The records were `CLD_EXITED` with status 23 and `CLD_KILLED` with status 15 (`SIGTERM`). In both cases `killpg(pgid, 0)` returned `EPERM` with only the unreaped leader left and `ESRCH` after `waitpid` returned the matching result. A second `waitpid` returned `ECHILD`. In the normal exit case both captured streams reached EOF while the leader had exited and a live member still held the group. That member is also a direct child of the probe so the probe can reap it.

The unreaped leader retains its PID in this parent-child relationship. A zombie-only group can still produce a group lookup result other than `ESRCH`. The gate accepts success or `EPERM` in that state, requires success with a live fixture member, and checks for `ESRCH` immediately after the final reap. `EPERM` can also reflect signal permissions, and neither success nor `EPERM` counts live members. Pipe EOF only describes the pipes. After reap the numeric ID has no ownership proof, and the final lookup is a snapshot. The probe does not force PID reuse, cover members that leave the group, or establish ownership across coordinator restart.

The current macOS probe consumes the final status with exact-PID `wait4(WNOHANG)`, the same primitive as the attempt owner. It checks that a running leader gives no reap, both earlier probes preserve the pin, the final normal and signalled exits decode correctly, and the next reap gets `ECHILD`. A positive `ru_maxrss` belongs to this wait result. Linux still uses `waitpid` in the probe and records no build memory. The hosted `scheduler_restart_rejoins_owner_and_replays_noisy_output_and_term` Rust test additionally checks that a waited child's resident allocation reaches the macOS attempt receipt and that the same value reaches keyed status after scheduler restart and replay. The closed-pipe helper regression checks that the receipt and memory stay unpublished while the helper keeps the slot. No new admission rule, aggregate memory estimate, or proof of runtime headroom follows from these checks.

To check that consuming the first observation breaks the probe, run the same fixture through stdin with `WNOWAIT` removed. Expect a nonzero exit at the second observation with `ECHILD`. All children have bounded waits. Cleanup signals only unreaped direct children by positive PID and reaps them.

```sh
sed 's/ | os.WNOWAIT//' design/code-proof/owned_group.py | python3 -u -
```

### Linux held-group CPU and progress

Run on Linux with accessible procfs after building the coordinator.

```sh
cargo build --locked
python3 -B design/code-proof/linux_group_progress.py target/debug/chill
```

The probe first samples the idle scheduler, then checks a clean command
while an unrelated fixture performs 40 bounded serial forks. Separately it
holds a zombie workload leader and a live pipe-closed helper in the same
process group. At both ends of one three-second window it follows the zombie
leader's parent to the attempt owner, checks that the owner is the scheduler's
child running the internal owner entry, and checks unchanged process start
identities. It reads scheduler and owner counters back-to-back at each end,
with no CLI requests between samples. Deltas use each process's user and
system ticks, excluding its children, and a regressing counter fails the probe.
The final CLI wait must release with the leader's original exit 23 after the
helper leaves. The result is one bounded observation at the runner's clock-tick
resolution. [Linux procfs stat fields](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html)

Earlier runs labeled `idle daemon` and `held group, both pipes closed` read
only the scheduler. Those logs do not measure the attempt owner. The new
`held scheduler` and `held attempt owner` lines distinguish both processes
and carry no CPU budget.

## Launch and result reply boundaries

Run the same entry point as the macOS and Linux workflows from the repository root.

```sh
cargo build --locked
python3 -B design/code-proof/launch_windows.py target/debug/chill
```

Stock clients use private Unix sockets. The script patches disposable Rust source and starts a fresh fixture scheduler for each cut. The socket worker delivers the queued SUBMIT acknowledgement while the scheduler pauses.

| Cut in the disposable runtime | Evidence after loss and restart |
| --- | --- |
| Scheduler observes READY immediately before `ready.go()` | The durable record has a grant and exact nonce. The surviving owner observes EOF and writes an exact `NotLaunched` receipt. Restart persists abandonment under the same nonce. The workload leaves zero starts, same-key retry remains abandoned, and fresh B runs. |
| Scheduler returns from `ready.go()` before recording progress | A holds an independent workload lock and reports its exact parent and session. The drill kills the fixture owner and scheduler. With no receipt, A reports `cannot_verify`, and B is refused while A lives and after it exits. |
| In `server::exchange` before writing the terminal reply with retained output | The first `wait` loses the reply after the scheduler accepted the owner receipt. One A start. A replays both streams and exit 7. B runs normally. |

Each case retries the same key through three pairs of `submit` and `run` calls and checks the post-replay record for changes. The marker control demonstrates that a duplicate invocation remains visible even while waiting for A's lock. The script applies `drop-replay-fence.patch` and reruns the post-GO owner-loss cut. Its negative control succeeds only when independently observed lock contention proves that a fresh B started beside live A. An independent cut enables launch on pre-GO EOF. The assertion must reject the receipt and the workload marker must show one illicit start. The separate `check-mutant.sh` also reverses the replay patch and verifies the original probe again.

The [live owner integration test](attempt-owner-integration.md) covers the complementary case where only the scheduler dies after GO. These checks use one running host, foreground process groups, a retained key and working file and directory sync. They leave host reboot and physical power loss to separate checks.

## Private attempt owner (W1/W3)

Run `cargo test --locked --test attempt_owner owner_receipt` on macOS with
Python 3. The fixture uses `Storage::grant` and `attempt_owner::start` to exec
the real coordinator binary in owner mode. It uses these process boundaries.

| Boundary | Implementation and witness |
| --- | --- |
| Fence before launch | The owner requires a durable grant, reserves one directory per stable ID, and binds before READY. Killing the launcher at READY closes its inherited endpoint. The owner writes `NotLaunched` and the workload leaves no start marker. Injecting GO into the rendezvous does not launch. |
| Consume launch authority | The launcher consumes `Ready` to send one byte. The owner closes the handoff and invokes `Running` once in a separate process group within the owner's session. The fixture checks the session, group, descriptors, and one recorded start. |
| Detach and finish | The launcher dies after the workload reaches a gate. The workload writes 4,259,844 bytes per stream, completes its side effect, and exits 41. The exact retained prefixes are 4,194,304 bytes each. The receipt includes the original outcome, stream counts, and TERM intent. |
| Own signal and release | Status is read-only. A stale identity cannot cancel, repeated matching cancels produce one TERM, and a partial frame times out. `Running::finished` still requires joined captures, a reaped leader, and proven group absence. Owner loss leaves neither a usable control socket nor a receipt. |

A negative control in a disposable source copy can replace
`handoff.read_exact(&mut byte)?;` in `send_ready` with
`if handoff.read_exact(&mut byte).is_err() { return Ok(()); }`.
The pre-GO crash case must then fail its `NotLaunched` assertion.

The [normal scheduler path](attempt-owner-integration.md) persists the full nonce
with the grant before calling `start`, reaps its owner child where possible,
and reconciles using the exact identity. Control replies begin after the handoff ends. The short socket name
is a locator. A legacy grant without a nonce,
a failed GO write, or an absent receipt after owner loss supplies no automatic
release evidence. Receipt readback checks the identity and syncs the receipt
directory to cover the interval between rename and the owner's directory sync.
The owner receipt records the observation. The scheduler records its
acceptance before releasing the slot. This proof covers foreground members
of the owned process group and process loss on one running host.

## Queued caller ownership

`cargo test --locked --test m1 keyless_run_withdraws_only_if_its_caller_departs_before_grant`
uses a bounded, occupied slot and discovers both exact CLI PIDs via `status`.
The first CLI is killed and reaped. Its request must have a durable
`owner_departed` result across restart, no grant timestamp and no start marker.
The second survives a watcher disconnect, launches, then loses its caller.
A new wait must replay the command's bytes and exit status. For the failing
example, force the caller sample to return live in `Scheduler::advance`. The
first command then crosses the grant boundary and the test fails.

`server::exchange` authenticates the socket UID and obtains the kernel handle
before sending the request to the scheduler. On Darwin, the last peer PID
generation is sampled before EVFILT_PROC registration and checked again after
a fresh same-socket reply. See `darwin_rejects_challenge_reply_written_by_a_different_process`
for the socket relay falsifier. Linux takes an SO_PEERPIDFD from the original
peer. Both rely on kernel exit delivery. `Scheduler::advance` consumes the
handle once and calls `Storage::grant` only after a live sample. Withdrawal uses
the same durable record and terminal history as other outcomes. Replay never
restores queued launch authority. A physical exit racing after the sample can
still be followed by launch. The PID saved in the record is for discovery.


`cargo test --locked --test m1 caller_withdrawal_and_attempt_rejoin_share_one_grant_slot`
crosses the two ownership boundaries. A dead keyless caller is withdrawn as it
reaches the front of the queue. The next keyed attempt starts once, survives
scheduler death, and returns its original bytes and exit 7 to an independent
waiter after same-key reconnect. The restarted scheduler queues a durable
successor behind the recovered holder and admits it once the original receipt
settles the slot.

## Natural macOS sleep and full wake

Use a locally built coordinator from the revision being checked. This attached
invocation creates a private state directory and runs a disposable `serve`:

```sh
python3 -uB design/code-proof/sleep_wake.py natural target/debug/chill --seconds 300
```

Wait for **Armed**, then let the Mac sleep through normal use and wake it fully
before the awake-time budget expires. Time asleep does not consume the
budget. A clock gap observed at the boundary has up to eight additional
awake seconds for full-wake corroboration. The fixture can run and clean up
only while macOS is awake. Exit 0 requires hardware corroboration and all CLI checks.
Exit 2 means inconclusive hardware evidence, 130 means interruption, and
exit 1 means a fixture or assertion failed. Ctrl-C, SIGTERM and SIGHUP trigger
cleanup. Use a regular terminal with permission to bind a private Unix socket.

The drill uses the explicit durable `submit --key … --owner sleep-proof` route
without a waiting shell owner. A holds its slot behind a private socket gate,
B queues, and C queues then receives durable cancellation. The harness rereads
the same records and verifies empty capture before releasing A. After release,
`wait` must return exact fixture stdout, stderr and exit codes (A 23, B 0).
C must return the cancellation diagnostic and code 125, with no start marker.
The saved audit must put A's finish before B's grant, allowing equal
millisecond timestamps. An attempt-owner receipt can record A's original
start earlier than the scheduler first observed it. Fixture markers independently order A's end and B's
start. The teardown closes admission, reaps its coordinator, checks fixture
locks and registered workload and owner exits, and removes its state directory.

`CLOCK_MONOTONIC_RAW` measures elapsed time including sleep.
`CLOCK_UPTIME_RAW` measures elapsed host uptime excluding sleep, including
time when a particular process is stopped. The sampler discards clock reads
that straddle a suspend or long scheduling pause. The difference must show at least
one second of suspend time. UTC wall time correlates that gap with real
`/usr/bin/pmset -g log` power records and supplies the product's persisted
audit timestamps. Wall adjustments alone cannot admit a run. The power match
requires sleep entry and a full wake within the armed window. DarkWake alone
cannot supply the full wake. Missing, inaccessible or unmatched records leave
the hardware result inconclusive. The probe reports relative intervals and
fixture verdicts and keeps raw power messages in memory only. [Apple elapsed clock](https://developer.apple.com/documentation/driverkit/mach_continuous_time) · [Apple uptime clock](https://developer.apple.com/documentation/driverkit/mach_absolute_time)

```sh
python3 -uB design/code-proof/sleep_wake.py negative target/debug/chill
python3 -B design/code-proof/sleep_wake.py parser
```

The first command briefly stops only the disposable coordinator and proves
that a real status client is delayed without a host suspend gap. Freezing the
uptime sample in the same check must fail. The parser command uses synthetic
power rows to cover complete, darkwake-only, stale, out-of-order and
wall-adjusted evidence. Simulated clocks also cover sleep longer than the
awake budget, DarkWake without full wake, and a stop-only interval. CI runs
only synthetic checks.

## Submission pressure preview

The [scheduler fixture](../../src/scheduler/admission_preview_tests.rs) checks
that a reachable owner holds the single slot while requests keep their order.
It reads the saved preview after missing evidence, counter rollback, failed
acceptance and scheduler replay. The CLI fixture checks serial launch and
byte-stable replay of the same key.

```sh
cargo test --locked --bin chill accepted_preview_keeps_rollback_and_missing_evidence_out_of_grant_authority
cargo test --locked --bin chill admission_preview::tests
cargo test --locked --bin chill recovery_reply_keeps_legacy_json_and_full_width_preview_duration
cargo test --locked --test m1 contended_preview_preserves_fifo_and_replay_evidence
```

On macOS, `sh design/code-proof/pressure-decision.sh` runs the scheduler
fixture and two shared pressure controls in disposable source trees:

- Replacing the trusted floor with a rejected counter sample yields a false
  increase of 10 swap-out pages for a request still below that floor.
- Installing the prospective sampler before the record write lets a failed
  submission affect the next comparison. The fixture expects an increase of
  one page relative to the last accepted sample.

## Grant-time disk floor

The opt-in queue policy in [Usage](../../docs/usage.md#set-an-optional-disk-floor)
is checked by the scheduler before taking the FIFO head. The wait reason is
held in memory only. It is absent from the default and terminal job replies.

| Check | Platform | Evidence |
| --- | --- | --- |
| `disk_floor_is_opt_in_and_reports_below_floor_without_granting` | macOS and Linux | A floor above the reported capacity returns a numerical free-byte count and blocks the grant. |
| `losing_the_configured_volume_does_not_interrupt_an_existing_holder` | macOS and Linux | The existing owner finishes after the volume disappears. The successor stays queued and can be cancelled. |
| `disk_floor_retries_the_fifo_head_without_client_activity_even_while_paused` | Linux | The original FIFO head runs after the missing path appears, with ingress paused and no client traffic. The departed keyless caller never starts. |

The normal `cargo test --locked` suite covers these integration tests.
The idle disk fixture runs on Linux, where the first-grant pressure read
returns no level. On macOS, Critical can independently hold the head after
the disk recovers. The [controlled mailbox test](../queue-proof/reservations.md#scripted-first-grant-witness)
checks pressure recovery on both platforms.

On Linux, run `sh design/code-proof/disk-retry-control.sh` after the normal
suite. In one disposable checkout it removes the queue timeout and requires
both the disk-only test and the Critical-to-Warning mailbox test to fail
their named wake assertions. It then checks that allowing Critical or requiring
Normal fails the first-grant assertions. It restores the original source and
reruns the FIFO and mailbox tests. The control requires the expected test name
and exact assertion, so a build error or a zero-test run fails the control.


### Configured Cargo overlap at the real CLI boundary

Run `python3 design/code-proof/overlap_cli.py` from this checkout with the
locked Cargo dependencies available offline. The fixture compiles once into
its own short temporary directory. Only the grant-specific clock, pressure,
paging and CPU read is substituted in the disposable source copy. A second
injection stalls one specific PATH inspection in the worker test. The normal
CLI, durable grant and nonce-bound attempt owner run unchanged.

A trusted shell stands in for the configured Cargo proxy. Two gated commands
use `cargo build --offline --locked --jobs 2 --bin NAME --target-dir ABS`
with separate workspaces and targets. The shell checks each argument in order.
The fitting profile requires distinct grants before either gate opens, with
each workspace first in its own arm and with concurrent submissions in a
separate arm. With the same evidence, the smaller memory budget and
the stricter CPU reserve each keep the second job queued until the first
settles. Each arm checks one start per key, nonce-bound receipts and exact
exit and byte replay. The fitting arm submits two first-seen jobs
concurrently with the trusted alias in position 13 of 43 PATH entries.
The stalled lookup arm checks that ordinary status and another
eligible submission still work, and that the shadow driver cannot inherit
the configured estimate. The extra-option arm verifies that an unrecognized
`--features` invocation waits and then runs serially with its arguments intact.
This is a deterministic admission and custody check.
Real Cargo costs, capacity calibration and foreground response require
separate macOS field evidence.

For the separate stock-tool check, use a verified stock Chill executable with
the configured-overlap code, in an authorized macOS window. Keep your normal
PATH with the installed rustup Cargo proxy. Supply the accepted CPU and paging
reserves to the fixture:

    python3 design/code-proof/overlap_cargo.py /absolute/path/to/chill \
      --min-cpu-idle "$idle_basis_points" \
      --max-swap-in "$swap_in_bytes_per_second" \
      --max-swap-out "$swap_out_bytes_per_second"

This runs two independent, dependency-free Cargo projects with separate
targets. Both real build scripts must reach their gates while both exact
grants remain held. The script checks exit, captures, replay and receipt
identities without replacing a kernel reading. Job flags and example
memory/disk reserves are fixture inputs. This does not calibrate real
workload capacity or exercise Cargo's default internal parallelism.

Run the same command with `--fail-after-grant` for the failure control. It
raises a deliberate error after the first real durable grant, independently
opens each owned gate, observes exact settlement and owner-socket retirement,
and reaps the fixture daemon. The control passes only when it sees the
original error and proves cleanup. On uncertain cleanup, either drill keeps
its scratch directory. After opening the gates, the fixture can ask Chill to
cancel each confirmed and unsettled key once within the remaining cleanup
window. It reaps its daemon only after exact settlement and owner-socket
retirement. Run `python3 -B design/code-proof/check-overlap-cleanup.py` to
check these decisions without starting a daemon or workload.

If cleanup reports that it left a daemon untouched, keep the reported state
directory. Use the reported binary with that directory as `CHILL_STATE_DIR`.
Run `status ID` for the reported fixture keys. If the original fixture
daemon is still serving that directory, use `cancel ID` for a confirmed
fixture job that remains active. A cancellation reply does not prove exit.
Check the terminal records, matching receipts and retired owner sockets
before stopping the verified fixture daemon or removing the directory.
The reported daemon PID identifies what the fixture launched. Verify its
current identity before any action. Leave the state intact if ownership or
settlement remains uncertain.

### Optional helper diagnostics on macOS

`python3 -B design/code-proof/helper_observation_model.py` checks the ordering
of receipt publication, descriptor reservation, expiry, unlink, and startup.
The model allows optional directory changes to survive or be lost on crash.
It assumes an atomic authoritative row replacement and a reserved descriptor
that cannot recreate its unlinked name. Startup uses the existing state scan
to discover observation files. A matching job and nonce retain the file only
while the row has an audit and describes an active or exited grant.

After fetching the locked dependencies, run
`python3 -B design/code-proof/helper_sidecar_faults.py`. The fixture builds a
disposable binary and drives submit, wait, incident and retirement against
private state. It injects a pathname collision, delayed reservation and write
across expiry, and a concurrent read across expiry. The singleton retirement
case requires refusal during execution and again after exact receipt adoption
while the control endpoint is held open. It then expects success after the
endpoint retires while the optional writer is still delayed. The
fixture verifies core status, output and receipt bytes throughout.
