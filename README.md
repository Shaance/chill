<a id="workstation-coordinator"></a>

# Chill

Chill gives coding agents a shared build queue on macOS. When Codex and Claude Code send builds to Chill, one runs and the other waits. If a chat closes, another agent can pick up its saved job without starting the build again.

**Source preview.** Build the `chill` command from this checkout.

## Give this to your coding agent

> Use the `chill` skill to run this project’s usual build. If the skill is not installed, read `skills/chill/SKILL.md` in the Chill source I supplied. Reuse the queue in our project notes or handoff. If this is our first run, set up a temporary queue. Save what another chat needs to pick up the job, and tell me whether the build passed.

The agent can read the [bundled skill](skills/chill/SKILL.md) directly. To make it available in future projects, [add it to Codex or Claude Code](docs/usage.md#add-the-chill-skill-to-your-agent).

For a first run, the agent needs Rust 1.89+, Cargo and a macOS C toolchain. It can [build Chill and start a queue](docs/usage.md#run-in-the-foreground) in its own shell.

<a id="opt-a-project-build-into-the-queue"></a>

## Use it in a project

Before submitting a build, the agent saves the paths to `chill`, the shared queue directory and the job’s key file. Another chat can use them to see why the build is waiting or collect its output and exit code. [Shell example](docs/usage.md#hand-a-build-to-another-chat)

In a Cargo trial, Claude Code queued behind a terminal. Codex rejoined Claude’s build with the original key, then got Cargo exit 101 from its own deliberately broken build.

## Try the local queue

<a id="terminal-1"></a><a id="terminal-2"></a>

[Try queueing and replay in two terminals](docs/demo.md) with a temporary queue.

## Where Chill is headed

The goal is a Mac that stays responsive while agents work. Planned features include showing which sessions hold memory, asking Herder to release finished workers that can resume, and letting builds overlap when measurements show the Mac has room. [Roadmap](docs/roadmap.md)

## Details

- <a id="submit-and-rejoin-explicitly"></a><a id="queue-behavior"></a><a id="inspect-recent-builds"></a>[Setup and command reference](docs/usage.md)
- <a id="recover-a-held-slot"></a>[Recover a held slot](docs/usage.md#recover-a-held-slot)
- <a id="run-at-login-on-macos"></a>[Run at login or remove](docs/usage.md#run-at-login-on-macos)
- [Reproduce the formal checks](design/launch-proof/README.md#reproduce-independently)
- <a id="roadmap"></a><a id="responsibilities"></a><a id="why-a-standalone-release-comes-first"></a><a id="record-progress"></a><a id="after-the-first-two-releases"></a><a id="prior-art"></a>[Design](DESIGN.md) and [release milestones](docs/roadmap.md)

For a hosted copy of this project, report issues in that repository with the command, expected and actual behavior, and sanitized output.
