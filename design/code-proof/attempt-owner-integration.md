# Attempt owner through the ordinary CLI

Run the locked Rust tests on macOS, then run these checks from the repository root.

```sh
cargo build --locked
python3 -B design/code-proof/launch_windows.py target/debug/chill
python3 -B design/code-proof/probe.py target/debug/chill
python3 -B design/code-proof/cancel_delivery.py target/debug/chill
```

The scheduler writes the job ID and nonce in one durable grant before it can
consume its permit. The owner validates that identity before binding READY.
The disposable cut in `launch_windows.py` kills the scheduler at that boundary.
On replay the CLI adopts `NotLaunched`, denies a same-key launch, and admits B.
A second cut drops the terminal reply after the scheduler accepted the receipt.
The next `wait` replays both streams and the original exit code. The slow
receipt cut holds a real publication before rename across multiple control
deadlines. The live owner answers `Finishing`, the same wait stays attached,
and no release offer appears. The original exit and both streams arrive
when publication continues.

The `unissued_owner_handoff_spends_only_the_failed_key` test removes execute
permission from the fixture scheduler's executable after it has started. The
next owner spawn fails before the scheduler can write the private identity or
invocation. In the handoff model this failure happens before `start_owner`,
while the permit is still local and no GO can have been delivered. The
scheduler settles the grant as `SpawnFailed` and clears the holder only after
the terminal write succeeds. Restoring execute permission lets a different key
run. The first key returns the saved error, with zero workload starts and no
capture files. An error inside the ready result or while writing GO still
requires owner evidence and is covered by the separate launch-window checks.

The real CLI test `scheduler_restart_rejoins_owner_and_replays_noisy_output_and_term`
kills the daemon while the gated build is running and discards the first cancel
reply. A successor rejoins and retries TERM, and a second daemon loss leaves the owner draining both noisy streams with
no observer. The next daemon replays the matching 4 MiB prefixes and exit 41.
The Darwin delivery probe checks the kernel's rejected TERM and the recorded rejection.

The `unsupervisable_owner_offer_is_withdrawn_and_late_receipt_preserves_release`
test stops the original owner, resumes it, and checks offer withdrawal. It also
restarts during a later hold, rejects an old offer and a wrong-nonce receipt,
attests release, then adopts late A while B is running. A retains its release
decision. B retains its original record and slot.

`probe.py` kills the fixture owner as well as the daemon to exercise uncertainty
with no receipt. The saved replay mutation drops that unresolved holder. The
independent lock witness must then observe B overlap A. These checks exercise
one host with owned foreground groups. They assume a functioning local filesystem
and use exact owner messages and receipts as evidence.
