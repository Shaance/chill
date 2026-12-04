# Usage

[Back to the two-terminal demo](demo.md)

## Run in the foreground

Build the binary and start a foreground daemon from the repository root.

```sh
cargo build --locked
export CHILL_STATE_DIR="$(mktemp -d /tmp/chill.XXXXXX)"
printf 'Executable: %s\nQueue directory: %s\n' "$PWD/target/debug/chill" "$CHILL_STATE_DIR"
./target/debug/chill serve
```

For an existing queue, set `CHILL_STATE_DIR` to its original directory. Chill
requires an explicit directory. If a shell still exports
`WORKSTATION_COORDINATOR_STATE_DIR`, the two settings must point to the same queue.
Older scripts can keep using the earlier variable by itself.

## Try the experimental macOS pressure monitor

Use a disposable queue and leave it empty. Run these commands from the
repository root.

```sh
cargo build --locked
export CHILL_STATE_DIR="$(mktemp -d /tmp/chill.pressure.XXXXXX)"
printf '%s\n' "$CHILL_STATE_DIR/pressure/monitor.json"
./target/debug/chill serve --experimental-pressure-monitor
```

Read the printed JSON path in another terminal. Stop the trial with Ctrl-C.
Ordinary `chill serve` leaves the monitor off. The report keeps up to 64 events
and contains host pressure levels, swap-in and swap-out rates, and queue counts
for a dry decision. It is local and records no job identifiers, owner labels,
notifications, or cleanup actions.

Every report is a historical observation with `verified_present_health: false`.
`last_sample` has the wall-clock capture time and the monotonic sample time when
available. Report refresh does not advance those times. Healthy operation
refreshes the file about once a minute.
Missing or old reports, including ones left after the daemon stops, give no
current health reading. A new monitor start creates a new epoch.
The epoch timestamp is the first capture's wall-clock time.
Retained events are owner-private historical data and are unauthenticated.

The monitor aims to sample every four seconds. Paging comparisons require two
compatible samples no more than twelve seconds apart. Missing or incompatible
samples interrupt the evidence streak. On macOS, two continuous-clock readings
bracket each awake-clock reading. An endpoint wider than 250 microseconds is
unverifiable. A capture must finish within one sample interval. Both the capture
and the gap between sample endpoints need evidence that bounds suspend time to
one millisecond per check. The full counter interval can include up to two such
allowances. Wider or ambiguous bounds produce unknown paging.
A duplicate or reversed clock reading, or a drop in either swap counter, cannot
establish a new baseline. Paging stays unknown until compatible readings reach
the last trusted clock and counter levels. The first restored reading seeds a
baseline. The next comparable reading supplies the rate. An unsignaled counter
reset can therefore leave paging unknown for the rest of that monitor lifetime.

An episode opens after four consecutive
comparable warning or critical readings if at least two of their three internal
intervals reach 1 MiB/s in either swap direction. Five consecutive comparable
normal readings with four quiet internal intervals close it. An episode can
record one dry decision when the live queue reports zero held and queued jobs.
These experimental values are development defaults. An epoch or dry decision
does not authorize any action.

### Read the local incident history

Run `chill incident` with the daemon's `CHILL_STATE_DIR`. It prints one JSON
report without starting a daemon or writing to the queue. It distinguishes a
recorded quiet reading from absent, unavailable, or interrupted evidence.
Present pressure is reported as unknown. Retained events are historical and
unauthenticated.

The latest monitor's opening rule and its retained readings explain why an
episode opened.
A retained dry decision reports the queue counts and that the observer took no
action. When the decision details are missing, a retained closing event can
still tell whether the monitor recorded one. Actions by workload owners remain
unknown. The next comparable reading follows
the decision and can precede the episode's close. The report identifies missing
opening evidence and older episodes that ended without recorded closure. The
monitor does not track a follow-up tied specifically to closing an episode.

To include one previously collected workload sample, use
`chill incident --attempt-report "$receipt"`. It reads one regular file of up
to 512 KiB and reports the sample's CPU and footprint over its own interval.
The current formats lack a shared boot identity and monotonic interval, so the
workload is shown separately with correlation unavailable.

On macOS, use `chill incident --job ID` to check helpers observed inside a
finished job's process group. Chill retains up to 64 observed process identities
per job and marks a full sample or record as truncated. Even a long-lived
helper can be missed if it leaves the group between samples. The query checks
the host, boot, and process birth. It reports per-process physical footprint
when available. Footprint can include shared pages and cannot predict how much
memory would be freed.
When a retained observation is available, `coverage.recorded` counts just its
distinct recorded identities. On the same boot, `coverage.current` counts
those confirmed live, departed or replaced, and unresolved. The footprint
counts apply only to confirmed live identities. A measured zero counts as
available. A stale or unknown boot leaves `coverage.current` null. The
existing `truncated` flag does not say how many identities were missed.
New helper observations are written to a bounded, private file after the
core attempt receipt and control socket are finished. An eligible service
retirement can proceed after that core result is adopted, even if the
optional write is pending. A query reports the observation as unavailable
while the file is missing, empty, incomplete, or unreadable. When diagnostics expire, Chill removes the observation file and
the query reports `diagnostics-not-retained`. The query stops exposing the
observation when expiry commits. Chill then unlinks the file and retries any
remaining expired files during startup.

## Opt a project build into the queue

Put `chill` on `PATH` and give the terminal, Claude Code,
and Codex the same `CHILL_STATE_DIR` as the running daemon.
In a Cargo project whose build instructions say to run `./scripts/build` from
the project root, change that script's final `cargo build --locked` line to
the following. Keep the shared build instruction as `./scripts/build`.

```sh
exec chill run -- cargo build --locked
```

The build keeps the project's working directory. Its stdout, stderr and exit
status come back through the normal entry point after the build finishes.
Running `cargo build --locked` directly deliberately bypasses the queue, as
does any other entry point that runs Cargo directly. If the daemon is
unavailable, `./scripts/build` reports the connection error.

Use this entry point for non-interactive foreground builds whose helpers
stay in the build's process group. The coordinator provides empty stdin.
The slot stays held until the build and its group finish and the output
pipes close. The caller owns a keyless request while it waits for a slot.
The scheduler withdraws the request if it observes the caller's exit before
granting the slot. An exit after the scheduler's final check can still leave
a build running. After grant, Ctrl-C detaches the caller. Find a live
request's ID with `chill status` from another shell. Use
`chill status ID` to see why it is waiting,
`chill wait ID` to rejoin it, or
`chill cancel ID` to request cancellation explicitly.

For a build that should stay queued when the caller leaves, use a durable
key file in an owner-private directory. Run this from the project
root, choosing a path for this specific attempt.

```sh
chill run --key-file /absolute/path/build.key -- cargo build --locked
```

To rejoin later, use the original key file.

```sh
chill wait --key-file /absolute/path/build.key
```

If submission was interrupted, check `status --key-file` with the original
path first. Repeat `run` with the same key, working directory, arguments and
environment to recover a lost submission reply. If the original submission
used the earlier state variable, keep that shell environment for the retry.
The same key never starts
another build, even after you edit the sources. Choose a fresh key file for
a new attempt.

## Hand a build to another chat

Put the directory containing the `chill` executable on the submitting shell's `PATH`. From a source build, this is the absolute `target/debug` directory in the Chill checkout.

Use the shared queue’s absolute `CHILL_STATE_DIR`. If your build script accepts a durable key, use that entry point. If it uses keyless Chill, submit its underlying build command directly. Keep queued commands from submitting to the same queue again.

```sh
cli="$(command -v chill)" &&
state="${CHILL_STATE_DIR:?}" &&
[ "${cli#/}" != "$cli" ] && [ -x "$cli" ] &&
[ "${state#/}" != "$state" ] &&
attempt="$(mktemp -d "$state/attempt.XXXXXX")" &&
key="$attempt/build.key" &&
printf 'Executable: %s\nState directory: %s\nKey file: %s\n' "$cli" "$state" "$key" &&
"$cli" submit --key-file "$key" -- cargo build --locked
```

A successful `submit` means the job was accepted. Use `wait` before reporting the build result. Save the three printed paths with the task. In a fresh shell, set `cli`, `state`, and `key` to those paths.

```sh
export CHILL_STATE_DIR="$state"
"$cli" status --key-file "$key" &&
"$cli" wait --key-file "$key"
```

`status` shows why a job is waiting. For a retained result, `wait` replays stdout and stderr and returns the original exit code. If the output expired, it reports the outcome and exits 125. Check the same key after an interrupted submission. Choose a fresh key for a new build. [Opt in your normal build script](#opt-a-project-build-into-the-queue)

## Submit and rejoin explicitly

Use the printed directory for `CHILL_STATE_DIR` in each caller's terminal. Set `cli` to the binary's absolute path. Each caller can change to its own build directory before submitting.

```sh
"$cli" submit --key-file "$PWD/first-build.key" -- cargo build
"$cli" submit --key-file "$PWD/second-build.key" -- cargo test
"$cli" status --key-file "$PWD/second-build.key"
"$cli" wait --key-file "$PWD/first-build.key"
"$cli" wait --key-file "$PWD/second-build.key"
```

`submit` prints the job ID. `wait` and `status` also accept that ID directly. Use `run` with the same arguments as `submit` to submit and wait in one command. The key file is created before submission. You can also supply a pre-retained 32-character lowercase hexadecimal ID with `--key ID` on `submit` or `run`.

Keyed jobs remain eligible to run after the caller exits. Use `wait` to rejoin with the original key file. When submission itself was interrupted, first use `status` with that key file. Retrying with the same key, working directory, arguments and environment rejoins the same job. Changing those inputs with the same key produces a conflict. Use a fresh key file for a deliberate second build.

Keyed submissions show `owner=key:ID` by default. Add `--owner agent:review` after the key option and before `--` to save an explicit label. A replay may omit the label or repeat the stored label. An explicit change conflicts. Labels are audit information.

For a shell command tied to the caller while queued, use `"$cli" run -- cargo test`. Run `status` without arguments from another shell to find its queued or running ID by `owner=caller:PID`, then use `wait ID` to rejoin. Keep the ID while the job is active if you need it later. Use a keyed submission when you need a durable ID before starting. The status listing keeps IDs out of the command's output streams.

Keyless submission requires a verified exit handle. If macOS process observation or Linux `SO_PEERPIDFD` is unavailable, submission reports the error before accepting the job. On Linux, a denied socket option can report `EPERM`, and an unavailable option can report `ENOPROTOOPT`. Use a keyed submission in either case.

The scheduler samples the handle immediately before writing the launch grant. If exit is already observable, `status ID` records `owner_departed` and the command never starts. An ambiguous sample withdraws the job as `owner_unverified`. The caller can exit after the sample and the build can still start or finish. Closing a wait socket leaves the original caller's queue eligibility intact. After grant, the attempt owner controls the build's lifetime. In status, the recorded caller identifies the submitting shell and the running PID identifies the workload.

To cancel a build, use its key file or the job ID.

```sh
"$cli" cancel --key-file "$PWD/second-build.key"
```

For a queued build, `cancel` withdraws the command permanently under that key. `status` shows `cancelled` and `wait` exits 125. Repeating the cancellation returns the same outcome, including after a daemon restart.

For a running build, `cancel` makes one explicit TERM attempt against the owned process group. After the leader exits and both output pipes close, a same-group helper stays reachable while the attempt owner holds the unreaped leader. `signalled` reports kernel acceptance. `no-signalable-member` reports a missing group or insufficient permission. `unavailable` reports that delivery could not be confirmed. The terminal result records the request and its delivery outcome. Repeating `cancel` sends no further TERM and returns success only for a withdrawn queued build or a recorded kernel acceptance. Older results that record only the request show `acceptance-unknown` and a cancel retry exits 125. Use `wait` to collect the leader's actual exit code or signal and retained output.

A granted build survives the exit of its submitting shell or waiting terminal. A build that ignores TERM keeps the slot until its group finishes and both captures drain. Helpers that leave the process group are outside this lifetime. Linux requires visible procfs process entries in the coordinator's PID namespace. The membership scan guides when to reap the leader. After reaping, only a kernel group lookup returning ESRCH confirms absence and allows release. If wait ownership is lost or group absence is still unconfirmed after reaping, `status` reports `signal_unavailable` and the slot stays held.

If `status` shows `cancellation-pending`, the scheduler has withdrawn the command and couldn’t save the cancellation. Retry `cancel` with the same ID. If the daemon restarts first, recovery reports `cancelled` or `abandoned` according to the record it finds. Either outcome prevents launch.

## Queue behavior

- One scheduler owns the local state directory and processes accepted jobs in order. By default it admits up to 32 waiting jobs in addition to one active build. A full queue refuses new submissions so the caller can retry with its original key. Use a short, owner-private directory on a local filesystem. The client connects to the configured daemon and reports connection failures.
- Builds inherit the caller's working directory, argument and environment bytes, and receive empty stdin. They run in a separate process group. Submit foreground build commands that keep their work in that group. The slot waits for the build leader, output capture and its process group to finish. A lingering helper that retains a pipe or stays in the group can keep the slot occupied. A build must finish without waiting on another submission to this coordinator.
- `wait` replays both streams separately after completion and returns the build's exit code or `128 + signal`. Capture retains the first 4 MiB of each stream, and wait reports truncation or incomplete capture. A broken replay connection may already have delivered a prefix. A new wait starts from byte zero. `status` shows the queue reason and submission, grant, observed start, and finish times as Unix milliseconds while audit detail is retained. Grant time records the durable authorization. Start time records an observed spawn. The owner receipt supplies the timestamp when it settles the build.
- The 16 most recent settled records with an audit retain that audit and up to 8 MiB of captured output per result. Withdrawn jobs, failed launches and abandoned jobs count toward this window. Attested jobs with a live or unresolved owner enter the window once the daemon adopts an exact result. Their capture files can stay outside the window until then. A cleanup error can extend retention, and the daemon retries output cleanup on restart. For an expired exit, `status` reports `output-expired` and `wait` reports the recorded outcome and exits 125.
- Expiration leaves one compact JSON request record per accepted ID. It retains the fingerprint and outcome, with owner, grant identity and release evidence when recorded. Each claimed grant also leaves its claim directory and any published receipt. An exit receipt contains the attempt identity, outcome, start and finish times, per-stream byte counts and capture state, and TERM delivery information when recorded. Expiring the CLI audit does not remove this receipt metadata. The request records preserve deduplication, and the claim directories prevent a second owner from claiming a grant. These artifacts accumulate as distinct IDs and claims accumulate. Their allocated size depends on the filesystem. Raw command, working directory and environment stay in memory. Captured output can include secrets and remains in the owner-private state directory.
- A failed submission can leave an `acceptance-unknown` record if its directory sync fails. Such a request cannot launch. Restart marks queued records as `abandoned`. A private process owns each granted build and drains its output even if the daemon stops. After restart the daemon rejoins that owner or adopts its exact durable receipt. A grant that cannot be supervised or settled from a receipt stays held as `cannot_verify`. Legacy grants without an owner identity show `launch-unknown`.

### Set an optional disk floor

Create a regular `admission-policy` file in the owner-private
`CHILL_STATE_DIR` before starting the scheduler. Omit the file or use an empty
`volume_floor` list for the default serial queue behavior. An invalid policy
prevents the scheduler from starting and reports an error in the daemon's
stderr.

```json
{
  "volume_floor": [
    {"path": "/Volumes/Builds/output", "min_free_bytes": 1073741824}
  ]
}
```

Use unique absolute paths on responsive local filesystems and set each floor
as a positive integer in bytes. Keep the file at or below 64 KiB with at
most 16 entries. Each path must fit the platform's byte limit. The checks
run synchronously, so a stalled filesystem call can delay queue actions
including status and cancellation. If an unmount should hold the queue,
choose a directory inside the mount. The bare mount point could still
resolve on its parent filesystem.

Before granting the FIFO head, Chill checks the free space available to
ordinary users on the filesystem backing each path. A low or unreadable
path holds the head and its successors. Run `chill status ID` or
`chill status --key-file PATH` to see `admission_wait=below_floor` or
`admission_wait=unknown`, the affected path, and the time of the check.
Chill reports the free-byte count when it has one. A blocked head is
rechecked after 30 seconds even without client activity. Status requests do
not force an early check. Accepted jobs can still drain while paused, and
running jobs continue normally. The check does not reserve space.

### First-grant memory pressure on macOS

In the default serial queue and both overlap modes, an empty slot waits
when a fresh macOS memory-pressure read returns Critical. Normal, Warning
and an unavailable or unrecognized reading permit the usual dispatch. Linux
and other platforms have no pressure hold. Existing reservations and
second-slot grant or advice use their own checks.

Chill checks the slot and applicable disk floors first. When the head
passes those checks, Chill reads the kernel pressure level once. The
existing keyless caller check still runs after the resource reads. This
decision uses the decoded level at that instant. CPU, paging, earlier
pressure samples and wall-clock time are outside the decision.

A Critical result keeps the head queued in FIFO order. Chill reuses the
30-second monotonic queue retry deadline even when no clients are connected.
The retry checks disk eligibility again and can grant immediately on Warning.
Status and cancellation remain available during the wait. Keyed status shows
`first_grant_wait=critical_pressure` and `pressure_checked_at_ms` for the
held head. The timestamp records the last blocking check in Unix milliseconds.
It describes the queued decision as of that check. The hold and deadline
live in memory for the current scheduler run.

### Experimental opt-in for overlapping Cargo work

The optional `overlap` entry in `admission-policy` adds a resource reserve
for one additional grant on macOS. Keep at least one `volume_floor` for
responsive local paths. Omit `overlap` for the one-job queue. A valid pair
recovered after removing the entry or switching to observe keeps its holds
and drains before new grants.

Set `"mode": "observe"` inside `overlap` to evaluate the same configured
profile while keeping one grant at a time. Omit `mode` or set it to `"grant"`
to allow the experimental second grant. When work contends for the slot,
keyed `chill status` can show `second_slot_advice` and `advice_checked_at_ms`.
`advice_pressure` appears when the check reached the host probe. A failed
or unsupported reading appears as unavailable.
`advice_paging_window_us`, `advice_paging_page_bytes`, and the two swap
page deltas describe the measured window. To get bytes per second, multiply
the page delta by the page size and divide by the window in seconds.
The `advice_max_swap_*_bytes_per_sec` fields are the configured limits.
For CPU, the recorded idle and total tick counts give the exact fraction.
The configured minimum is `advice_min_cpu_idle_basis_points` divided by
10,000. `not_compared` means the decision has no operands for that check.
Use the decision reason to tell which check stopped the evaluation.
Older advice without these inputs shows `advice_inputs=not_recorded`.
`eligible` means the profile would permit a second launch at that check.
The contender stays queued until the existing job settles. A disk reason
here describes the two-job check, and a fresh serial disk check still governs
the next launch. Chill retains the latest comparison in the job's audit when
it normally writes the next state. A restart before that write can lose it.

For a fresh queue, [build Chill and create a local queue directory](#run-in-the-foreground)
owned by you with mode `0700`. Save the policy as a regular file named
`admission-policy` at the root of that directory, then run `chill serve` with
`CHILL_STATE_DIR` set to that directory. Chill reads the file at startup.
For an existing queue, run `chill service pause` with its `CHILL_STATE_DIR`
and let accepted work finish before updating the file and restarting.
If the queue was accepting work before the change, run `chill service resume`
after restart with the same `CHILL_STATE_DIR`. A deliberate pause persists
across restart.

This example uses hypothetical estimates and reserve values for a dedicated
build Mac. Use your own estimates, limits and paths.

```json
{
  "volume_floor": [
    {"path": "/Volumes/Builds/work", "min_free_bytes": 8589934592}
  ],
  "overlap": {
    "cargo": "/Users/build/.cargo/bin/cargo",
    "max_jobs": 2,
    "build": {"memory_bytes": 4294967296, "scratch_bytes": 2147483648},
    "check": {"memory_bytes": 2147483648, "scratch_bytes": 1073741824},
    "profile": {
      "server": {
        "memory_budget_bytes": 17179869184,
        "margin_bytes": 2147483648,
        "min_cpu_idle_basis_points": 2000,
        "max_swap_in_bytes_per_sec": 0,
        "max_swap_out_bytes_per_sec": 0
      }
    }
  }
}
```

Set `cargo` to an absolute path to a Cargo driver you trust, such as your
installed rustup Cargo proxy. Chill resolves symlinks and verifies the
canonical executable and parent directories are owned by you or root and
have no POSIX group or other write bits. These checks assume operator
control of ACLs, executable loading and project configuration. The estimate
applies to the configured driver without selecting a compiler. Cover the
toolchains and workspace configuration that driver may choose. Explicit
toolchain overrides and compiler wrappers run alone. An eligible submission
uses the configured executable selected when the queue accepted it, with the
original arguments, directory and environment. If another lookup is busy or
PATH cannot be classified, the submission keeps the usual serial launch.

Set `max_jobs` to the largest explicit Cargo jobs count eligible for
overlap. Give `build` and `check` their own memory and scratch estimates.
This trial recognizes direct `cargo build` and `cargo check` with `-j N`
or `--jobs N` and the optional `--locked`, `--offline` and `--release`
flags. It also recognizes one
`--bin NAME` and one `--target-dir ABS`, both as a flag and a separate value.
The binary name can have up to 255 ASCII bytes. It starts with a letter,
digit or underscore, and can also contain hyphens after that. The target
path must be absolute, fit the platform's path limit, and contain no glob
characters (`*`, `?`, `[`, `]`). Repeating a selector or the jobs option,
or adding an unsupported option, keeps the build serial.

Choose either `interactive` or `server` in `profile`. Changing only the
label gives the same admission decisions. The numeric values set the
reserve. CPU idle is in basis points from 1 to 10,000 (0.01% to 100%).
This example requires at least 20% CPU idle and zero observed swap-in
and swap-out over the sampling interval.

With an eligible build running and an eligible check at the head of the queue,
Chill adds their memory estimates and the margin. Here 4 + 2 + 2 GiB fits the
16 GiB budget. With a 7 GiB budget the check would wait with
`overlap_wait=reserve_budget`. Once the memory check passes, Chill adds both
scratch estimates to each disk floor. The example needs 8 + 2 + 1 GiB, or
11 GiB free, on the declared volume. With 10 GiB free the check would wait with
`admission_wait=below_floor`. If both checks pass, Chill still needs current
host evidence before granting the second slot.

Configure floors on the local volumes your builds can write to, including
target directories, intermediate output and package caches. Chill checks
only the declared paths. A target argument supplies no filesystem discovery,
ownership check or reservation. Even with two grants, Cargo can wait on
shared locks.
The additional grant also requires fresh, compatible macOS paging and CPU
tick deltas over paired capture envelopes, with normal pressure at both
ends. Each grant capture brackets the reads within 100 ms; the counters
are read in sequence inside that bracket.
An unknown running-job estimate or an unavailable host reading keeps the
FIFO head queued. A recovered owner has no in-memory estimate and drains
before another grant. On systems without macOS kernel evidence the queue
remains serial. Keyed `chill status` shows the current head's last checked
`overlap_wait` reason and when it can be checked again. A disk refusal uses
the existing `admission_wait` fields.

Estimates guide admission. A running process can exceed them. CPU idle is
a host-wide observation. I/O and foreground responsiveness are unmeasured
in this trial.

## Inspect recent builds

Run `chill status --recent` for any held jobs and the FIFO queue,
followed by up to 16 retained settlements, newest first. The view reports the
job ID, whether the slot was occupied when the request arrived, elapsed queue
time, observed start and finish times, and the recorded outcome. For a job
withdrawn before grant, the wait ends at withdrawal. A currently queued job
shows its elapsed wait so far. Missing or reversed clock observations produce
an unknown wait. A held job marked `cannot_verify` has an unknown outcome.

`status ID` and `status --recent` show `saving-result` when the live owner
is writing the final result. The slot stays held and `wait` continues
quietly until the coordinator can return the durable outcome. Launch
preparation remains `owner-pending`.

The view contains no command arguments, working directories, environment,
owner labels, captured output, or recovery offer tokens. It runs on demand.
Use `status ID` for the recovery details of a known job. Released owners still
awaiting a receipt, interrupted unaccepted submissions, and older expired
results can be looked up by ID but are outside this bounded list. Compact
records preserve the original ID and outcome after audit detail expires.

### See recorded history for an invocation

`status --recent` shows a workload history line below each held or queued
job. It uses only retained owner results from earlier jobs in this queue
with the same command, working directory and environment. Different request
keys can share those results. A first-seen invocation, or one without
matching retained results, shows unknown history.

Chill reports the largest recorded Darwin `wait4` peak RSS for the leader
and descendants accounted for at wait, plus the longest and latest
recorded start-to-finish intervals when both timestamps are valid. The
sample counts show how many receipts supplied each measure. Chill reports
observed exit outcomes and how many receipts record a TERM accepted by the kernel.
Nonzero exits, signals, and accepted TERM followed by a zero exit supply
lower-bound samples. Output truncation does not change a sample.

These observations do not measure the simultaneous process-tree peak,
I/O, disk high-water, cold or warm build state, or a broader workload
class. They do not change admission or the submission-time preview.

### Read the admission preview

With no overlap policy or with `mode` set to `grant`, `chill status ID`
also shows the diagnostic preview taken at submission. `reason` records
the actual slot at submission, and
`granted_ms` appears only after the existing FIFO scheduler grants the slot.
Submitting the same key again retains its original observation.
Observe mode evaluates the contending head while it is queued. The most
recent comparison can subsequently be retained with that job.

A request with the slot available shows `preview=not-applicable`. While the
slot is occupied, warning, critical or an observed positive
swap-out delta yields `preview=defer`. Otherwise it shows
`preview=insufficient-evidence`. This preview supplies no grant decision, and
workload memory stays unknown.

The macOS sampler reads kernel pressure and host-wide Mach swap counters.
Paging measures changes in native kernel pages across captures associated
with accepted requests in one scheduler lifetime. It uses the same clock
and counter checks as the pressure monitor, including a 12-second window
and checks for sleep during or between captures. An invalid capture,
missing counters, or a clock or counter rollback leaves the previous
trusted sample in place. The first compatible capture then establishes a
baseline without a paging delta. A compatible capture after a stale
interval can establish the baseline immediately.
Status shows timestamps relative to scheduler start and a paging duration
derived from the checked upper bound, both reported in whole microseconds.
The timestamps cannot be compared across restarts. The OS may cache its counter report, so a zero
delta supplies no evidence of an idle host.
An older audit without a preview shows `preview=unrecorded`. Records with no
retained audit omit preview fields. On unsupported hosts the observation is
unavailable.

## Recover a held slot

Run `status ID` to see the last known state of a held grant. The prompt labels **I verified this build stopped. Release its slot.** as the developer’s confirmation. Run the displayed `chill release ID OFFER` command only after confirming the original work cannot start or continue. A mistaken confirmation can cause overlap. The daemon rechecks the exact owner immediately before recording a new decision. Restored contact withdraws the offer. A restart retires offers without a saved decision.

The release command returns 0 for a durable decision and reports that the original result is still `launch-unknown`. It returns 1 for a stale offer and 125 if it could not confirm release. If the reply is lost, repeat the same command. A committed confirmation returns the original decision even if another build now holds the slot. The old request key stays spent. A late exact receipt can supply that job’s result and output. Its accepted release decision remains in the record, and a later job keeps its slot.

Keep the private state directory on local storage on one host. Moving or sharing it, including between cloned systems or containers, invalidates reboot inference. Linux machine IDs can be duplicated by cloning. Startup compares pseudonymous grant and current boot evidence from the OS and infers that local work from the old boot cannot continue or start when the host matches and the boot differs. Legacy grants or missing evidence require an explicit confirmation. New verified releases retain both pseudonymous samples. The operator release records the local socket peer UID, which establishes access as the daemon’s user. Processes sharing that UID are indistinguishable. Raw host identifiers stay out of the audit and logs.

## Run at login on macOS

From a terminal in your logged-in macOS desktop session, choose a short, persistent state directory on local storage. Use it for both the LaunchAgent and submissions. The example uses `~/.chill` for a first installation. For an existing queue, use its original directory. Stop any foreground Chill server using that directory before installing.

```sh
export CHILL_STATE_DIR="$HOME/.chill"
mkdir -p -m 700 "$CHILL_STATE_DIR"
chill service install
chill service status
chill service pause
chill service resume
```

Installation copies the current executable into the state directory and registers one per-user LaunchAgent. Existing state directories and the managed LaunchAgent retain their identity when you switch to the `chill` executable. Status reports whether the package is installed, whether launchd has loaded it, and whether the managed scheduler answered. Use the desktop terminal for installation, removal and restarting the managed service so the client can verify the LaunchAgent's identity. Pause uses the state directory's existing scheduler connection. It closes admission to fresh keys while accepted work drains. Matching keys can still rejoin, and resume reopens admission. Installation preserves saved admission, so resume explicitly if the state was paused.

A managed build from a protected folder such as Documents can trigger a macOS folder-access prompt.

To uninstall, pause, allow accepted jobs to settle, then run `chill service remove`. Removal refuses a busy scheduler or an unresolved execution owner. An optional diagnostics write can still be pending after the exact result settles and the execution owner's control socket retires. Removal keeps the original state directory with its job history. If removal is interrupted, repeat it to finish. While the plist remains installed, `service resume` can instead restart and reopen the managed scheduler. Completed removal leaves Paused. Start `chill serve` with the same directory and run `chill service resume` from another terminal to use it in the foreground.

After completed removal, `chill service status` connects directly to the same
queue's control socket. If the socket is missing or refuses the connection,
status exits 125 with empty stdout. Stderr names the endpoint and includes
the OS error.

To upgrade, keep `CHILL_STATE_DIR` pointed at the original state directory. Pause and let accepted work drain. Keep a copy of the previous `chill` executable outside the state directory until removal finishes. Use the new `chill` on your `PATH` for the following commands.

```sh
chill service remove &&
chill service install &&
chill service resume
```

If removal stops halfway through, repeat `service remove` with the same executable and queue. If a future version reports a different plist, remove it with the saved previous executable. A previous executable that predates `CHILL_STATE_DIR` needs `WORKSTATION_COORDINATOR_STATE_DIR` set to the original directory. If you only have the earlier installation's staged copy at `$CHILL_STATE_DIR/service-workstation-coordinator`, copy it outside the state directory before using it to remove the service.

If ending the desktop session stops the scheduler, its next start reports queued work as abandoned. Pause and let the queue drain before logging out.

## Add the Chill skill to your agent

The [Chill skill](../skills/chill/SKILL.md) teaches a coding agent to reuse the Mac's queue, submit a build once, and recover it from another chat. The source checkout and the Mac archive include the same `skills/chill` directory.

From the checkout or extracted archive, run the line for your agent. Keep that folder in place, then open a new chat.

```sh
# Codex
mkdir -p "$HOME/.agents/skills" && ln -s "$PWD/skills/chill" "$HOME/.agents/skills/"

# Claude Code
mkdir -p "$HOME/.claude/skills" && ln -s "$PWD/skills/chill" "$HOME/.claude/skills/"
```

Other agents can read `skills/chill/SKILL.md` directly. Give the agent your shared queue directory and the path to the `chill` executable if the project instructions do not already record them.
