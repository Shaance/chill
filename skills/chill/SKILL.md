---
name: chill
description: Use Chill to queue a project's build on a shared Mac, inspect why it is waiting, read recorded pressure incidents, or recover its original output and exit code when another agent takes over.
---

# Build with Chill

## Diagnose a wait or a slowdown

Disk floors and incident history are available in builds from current Chill main. The v0.1.0 release supports the serial queue and saved-job rejoin.

- **A build is waiting.** Restore the recorded `cli`, `CHILL_STATE_DIR` and key, then run `"$cli" status --key-file "$key"`. If another job is ahead, use `"$cli" status --recent` to find the head and `"$cli" status ID` for its details. For `admission_wait=below_floor`, report the affected path and how far available space was below the floor at the last check (`floor_bytes - free_bytes`). For `admission_wait=unknown`, report the path and say the free-space reading was unavailable. Chill rechecks a blocked head automatically, even without a connected client. Preserve the queue state and rejoin with `wait` using the original key. The queue owner sets floors on known local volumes before starting the daemon. [Disk floor setup](../../docs/usage.md#set-an-optional-disk-floor)
- **The Mac slowed down.** Use existing evidence first. If you already have a current Chill executable, set `CHILL_STATE_DIR` to the queue that ran the opt-in monitor and run `"$cli" incident`. It reads retained observations without a running daemon and distinguishes recorded quiet readings from missing or interrupted evidence. If you only have the saved `pressure/monitor.json`, read it directly. Report the readings it contains and mark any gaps as unknown. If neither path yields usable history, tell the user what is missing. Current pressure and workload attribution remain unknown. If asked to start a fresh capture, use a separate trial queue so the shared queue can keep running. [Read incident history](../../docs/usage.md#read-the-local-incident-history) · [Run a monitor trial](../../docs/usage.md#try-the-experimental-macos-pressure-monitor)

- **The owner supplied an overlap profile.** In grant mode, report `overlap_wait` when keyed `status` shows a blocked second slot. In observe mode, report `second_slot_advice`. Even `eligible` leaves the contender queued until the running job settles. Use the owner’s existing policy. [Profile modes](../../docs/usage.md#experimental-opt-in-for-overlapping-cargo-work)

Start in the project's usual build directory and keep its normal arguments and environment. If its build script already accepts a Chill key, pass the attempt's key to it. A script that only calls keyless `chill run` ties a queued request to the caller. For a build that must survive a chat closing, submit the complete foreground workload with a key. Preserve its setup and any resource-owning wrapper. Submit once at the outer entry point. A nested submission to the same queue can leave the outer build waiting for itself.

## Find the queue

Use the queue recorded in the project instructions or previous handoff. Set `cli` to the absolute executable path and export the shared `CHILL_STATE_DIR`. Check `"$cli" status`. To locate an installed executable, use `command -v chill`. If you only have the source, run `cargo build --locked` from the Chill source directory and use its `target/debug/chill`. Building requires Rust 1.89 or newer, Cargo and a macOS C toolchain.

For a first-time trial, choose one short, owner-private directory on this Mac and start `"$cli" serve` in a separate shell with that directory exported. Share both paths. Stop an owned trial server after accepted work finishes and keep the directory for replay. You can keep the Chill source path in the project notes for optional reference. The included `docs/usage.md` describes first-run setup.

## Respect the queue owner's admission policy

The released v0.1.0 CLI runs jobs one at a time. This source preview also defaults to one active build. With the owner's `overlap` policy on macOS, a trusted direct `cargo build` or `cargo check` that already declares a supported `-j N` or `--jobs N` can qualify for a second slot. The preview recognizes a single literal `--bin NAME` and `--target-dir ABS`. The owner declares floors for output and cache volumes. Keep the usual command, including any wrapper. Leave the owner's profile and estimates as supplied. [Overlap setup in the Chill checkout](../../docs/usage.md#experimental-opt-in-for-overlapping-cargo-work)

## Start a build another agent can collect

For a new build, set `key` to a fresh absolute path in a private directory. Record the executable, queue directory and key path with the task **before submitting**. The CLI creates the key file. Reusing that file refers to the original build even if the sources change. Substitute the project's underlying non-interactive command for the Cargo example.

```sh
"$cli" submit --key-file "$key" -- cargo build --locked
```

`submit` prints a job ID when the queue accepts the request. Use `wait` to learn whether the build passed. If the submission reply is lost, check the original key in the same queue. If submission needs retrying, repeat it with the same key, working directory, arguments and environment.

## Rejoin a build

In a fresh shell, restore the three recorded paths. Export `CHILL_STATE_DIR`. If an upgrade replaced the recorded executable, point `cli` at the installed `chill` and keep the original queue and key. If the foreground trial server you own has stopped, restart `"$cli" serve` in a separate shell using that same directory. For a managed queue, check `"$cli" service status` and follow the owner's recovery procedure. On restart, Chill can report a previously queued job as abandoned. Report that outcome before starting another attempt.

```sh
"$cli" status --key-file "$key"
"$cli" wait --key-file "$key"
```

If your wait times out, rejoin the same job. Report the build's actual exit code and relevant output when retained. If capture has expired, `wait` exits 125. Report the recorded outcome from `status`. If asked to cancel, use `"$cli" cancel --key-file "$key"` for that job and check its outcome.

If Chill reports an unknown launch outcome, preserve the key and show the held request to the queue owner. The “Recover a held slot” section of `docs/usage.md` in the Chill source tree describes the explicit recovery path. A timeout or an unknown outcome alone gives no evidence that the original build stopped.
