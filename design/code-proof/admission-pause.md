# Service admission

Run these commands against the same state directory as the foreground `serve`.

```sh
chill service pause
chill service status
chill service resume
```

`pause` lets accepted jobs finish and refuses fresh submissions until `resume`.
The refusal exits 125 and leaves the ID available for a later submission.
A caller-owned `--key-file` can still hold a proposed ID. The client creates
that file before contacting the service so the ID is recoverable after a lost
reply. Previously accepted keys can rejoin and job status, wait, cancellation,
and release remain available.

Successful commands report `admission=paused` or `admission=open`. A failed
write leaves admission closed and `service status` reports
`admission=unconfirmed`. Status only observes the running scheduler. Retrying
`pause` or `resume` can write a confirmed decision. On restart the scheduler
uses the surviving preference after replay syncs the directory. Older state
directories without a preference start open. If the scheduler is unreachable,
`service status` exits 125 without printing a mode.

## Verification

For every fresh key, the scheduler must observe confirmed open admission in
the same mailbox turn as its first durable acceptance write. The scheduler
serializes this turn with preference changes. Its existing-key lookup precedes
the check, and its grant loop uses only already accepted jobs. An admission
change takes effect after `Storage::replace` syncs the directory. Visible
bytes following a failed write do not supply that confirmation.

The CLI drill holds the actual scheduler between rename and directory sync,
sends a fresh submission, and checks its refusal and absent record. It exercises
an earlier accepted queue entry, exact output, stable caller proposals, and
replay of an acknowledged pause. Storage faults on both sides of rename check
the difference between visible bytes and the running scheduler's confirmed
state. Retry and restart exercise the two recovery paths. A mutation bypasses
the mailbox admission check and must leave a fresh job record while paused.

```sh
cargo build --locked
python3 -B design/code-proof/admission_pause.py target/debug/chill
```

The drill uses a private scratch directory and the CLI. The assumptions are a
single scheduler holding the state directory lock and a local filesystem with
the existing atomic replacement and sync semantics.
