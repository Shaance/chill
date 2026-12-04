<a id="workstation-coordinator"></a>

# Chill

Chill gives coding agents a shared build queue on macOS. When Codex and Claude Code send builds to Chill, one runs and the other waits. If a chat closes, another agent can pick up its saved job without starting the build again.

At the keyboard, the goal is to keep your Mac responsive while agents build. When you leave it unattended, the goal is to finish more builds without losing time to swapping or a full disk. Configurable profiles for those two uses and automatic build overlap are planned.

**Source preview.** Build the `chill` command from this checkout for disk floors and incident history. The v0.1.0 release has the serial queue and saved-job rejoin.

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

## Where Chill is headed

Other planned features include showing which sessions hold memory and asking Herder to release finished workers that can resume. [Roadmap](docs/roadmap.md)

## Details

- <a id="submit-and-rejoin-explicitly"></a><a id="queue-behavior"></a><a id="inspect-recent-builds"></a>[Setup and command reference](docs/usage.md)
- <a id="recover-a-held-slot"></a>[Recover a held slot](docs/usage.md#recover-a-held-slot)
- <a id="run-at-login-on-macos"></a>[Run at login or remove](docs/usage.md#run-at-login-on-macos)
- [Reproduce the formal checks](design/launch-proof/README.md#reproduce-independently)
- <a id="roadmap"></a><a id="responsibilities"></a><a id="why-a-standalone-release-comes-first"></a><a id="record-progress"></a><a id="after-the-first-two-releases"></a><a id="prior-art"></a>[Design](DESIGN.md) and [release milestones](docs/roadmap.md)

For a hosted copy of this project, report issues in that repository with the command, expected and actual behavior, and sanitized output.
