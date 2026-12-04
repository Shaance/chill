<a id="workstation-coordinator"></a>

# Chill

Chill gives coding agents a shared build queue and lets you choose how hard they push your Mac. At the keyboard, you want it to stay responsive. As a build server, you want it to finish more builds. Starting another compiler can delay the whole queue if the Mac starts swapping or builds compete for disk I/O.

In v0.1.0, jobs on a shared queue run one at a time in submission order. If a chat closes, another agent can rejoin its job with the original key. [Source release](https://github.com/Shaance/chill/releases/tag/v0.1.0)

The source preview on `main` still defaults to one active build. It adds local disk floors and recorded pressure history. The queue owner can also opt in to a second slot for eligible Cargo commands on macOS. On macOS, a queued first build can still start under Warning, while Critical delays new starts and schedules a retry as running builds continue. [First-grant memory pressure](docs/usage.md#first-grant-memory-pressure-on-macos)

## Give this to your coding agent

> Use the `chill` skill to run this project’s usual build. If the skill is not installed, read `skills/chill/SKILL.md` in the Chill source I supplied. Reuse the queue in our project notes or handoff. If this is our first run, set up a temporary queue. Save what another chat needs to pick up the job, and tell me whether the build passed.

The agent can read the [bundled skill](skills/chill/SKILL.md) directly. To make it available in future projects, [add it to Codex or Claude Code](docs/usage.md#add-the-chill-skill-to-your-agent).

For a first run, the agent needs Rust 1.89+, Cargo and a macOS C toolchain. It can [build Chill and start a queue](docs/usage.md#run-in-the-foreground) in its own shell.

<a id="opt-a-project-build-into-the-queue"></a>

## Use it in a project

Before submitting a build, the agent saves the paths to `chill`, the shared queue directory and the job’s key file. Another chat can use them to see why the build is waiting or collect its output and exit code. [Shell example](docs/usage.md#hand-a-build-to-another-chat)

In a Cargo trial, Claude Code queued behind a terminal. Codex rejoined Claude’s build with the original key, then got Cargo exit 101 from its own deliberately broken build.

## Ask the agent what happened

- **“Why is my build waiting?”** Ask the agent to check the original job. The queue owner can set an optional free-space floor on each known local build volume. If a floor blocks the head of the queue, Chill reports the affected path and rechecks it automatically. [Set a disk floor](docs/usage.md#set-an-optional-disk-floor)
- **“Why did my Mac slow down?”** Ask the agent to read Chill’s recorded pressure history and tell you what it observed. `chill incident` reads the opt-in monitor’s saved history. Current pressure and the cause of a slowdown remain unknown. [Read the incident history](docs/usage.md#read-the-local-incident-history)

## Try the local queue

<a id="terminal-1"></a><a id="terminal-2"></a>

[Try queueing and replay in two terminals](docs/demo.md) with a temporary queue.

## Choose how much work can overlap

The queue owner chooses an `interactive` profile for use at the keyboard or a `server` profile for a dedicated build machine. Both use the limits the owner supplies. Give Cargo build and check their own memory and scratch-space estimates. Chill checks both jobs’ estimates against the memory budget and disk floors, along with current memory pressure and recent paging and CPU idle readings. [Disk setup](docs/usage.md#set-an-optional-disk-floor)

For a serial trial, the queue owner can set `"mode": "observe"` under `overlap` to see which second launches the profile would allow while the queue stays serial. [Profile setup](docs/usage.md#experimental-opt-in-for-overlapping-cargo-work)

Only direct `cargo build` or `cargo check` through the configured trusted driver, already using a supported `-j N` or `--jobs N`, can get the second slot. The preview also recognizes a single literal `--bin NAME` and `--target-dir ABS`. The owner covers output and cache volumes through declared disk floors. Keep the usual build command. Wrappers, commands without an explicit jobs limit, and unrecognized work still use the ordinary serial queue. If evidence or capacity is missing, the waiting build can report why through `status --key-file` while the current build continues.

## Where Chill is headed

An incremental Rust check, a clean Rust build and a clean iOS simulator build can put very different demands on the Mac. The goal is for Chill to account for those differences without requiring a hand-tuned rule for every pair. The operator’s estimates guide admission. A running job can exceed them. Foreground responsiveness and disk I/O still need measurement. [Roadmap](docs/roadmap.md)

## Details

- <a id="submit-and-rejoin-explicitly"></a><a id="queue-behavior"></a><a id="inspect-recent-builds"></a>[Setup and command reference](docs/usage.md)
- <a id="recover-a-held-slot"></a>[Recover a held slot](docs/usage.md#recover-a-held-slot)
- <a id="run-at-login-on-macos"></a>[Run at login or remove](docs/usage.md#run-at-login-on-macos)
- [Reproduce the formal checks](design/launch-proof/README.md#reproduce-independently)
- <a id="roadmap"></a><a id="responsibilities"></a><a id="why-a-standalone-release-comes-first"></a><a id="record-progress"></a><a id="after-the-first-two-releases"></a><a id="prior-art"></a>[Design](DESIGN.md) and [release milestones](docs/roadmap.md)

For a hosted copy of this project, report issues in that repository with the command, expected and actual behavior, and sanitized output.
