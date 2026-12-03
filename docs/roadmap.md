# Roadmap

[Back to Chill](../README.md)

| Milestone | What becomes possible | Proof required to move on |
|---|---|---|
| M1. Two real builds queue and finish | Submit a pair of builds through one real coding agent and another caller. Start with one optional heavy build at a time. | Both get their output and exit status, including when an agent's wait times out. The second starts automatically. Compare against the same pair running unrestricted and behind a simple lock. |
| M2. Recover without losing or repeating work | Cancel, retry or reconnect without a surprise build starting later. | Prove that a request can consume launch authority at most once. Map that proof to the implementation and interrupt the executable just before and just after launch. Surface uncertain outcomes for recovery. |
| M3. Use it every day | Use the normal project build entry point from Codex, Claude Code or a terminal. Read a local explanation when a build waits. | Run the actual developer workflow, exercise a fresh login and reversible installation, and measure the service's cost while idle. This is the first usable private candidate. |
| M4. Open-source v0.1.0 | Another developer can install the standalone scheduler and reproduce the two-build example. | Verify a clean installation, license and notices, public-safe history and issues, and the exact tagged revision. The maintainer makes the visibility change at release. |
| M5. Integrate Herder | On a pressured Mac with an empty build queue, ask a workload owner to release a finished worker that can resume. | Herder verifies eligibility, the worker exits, the report survives, and the run resumes. Confirm active work survives and record whether the worker returns. The standalone queue still works without Herder. |
| M6. Admit safe overlap | Let familiar builds run together when there is headroom; automatically drain the queue after contention passes. | Compare serial, unrestricted and adaptive starts using the same builds. Measure foreground responsiveness, queue wait and time until both builds finish. Keep the simpler policy if the added complexity buys little. |
| M7. Explain pressure and attribute session helpers | Ask which sessions or apps held resources, which helpers were shared or came back, and what happened after an action. | Replay two sessions with a shared tool, an unrelated app, a detached helper and a respawn. Verify ownership confidence, footprint coverage and a readable incident history. M7 can run alongside M6 after Herder integration. |

Start with the [real-build comparison plan](../DESIGN.md#start-from-the-build-journey) and the [historical M1 result](../design/code-proof/README.md#historical-m1-result). The [ownership design](../DESIGN.md#recovering-a-held-build-slot) and [formal verification gates](../DESIGN.md#formal-verification-gates) describe what must be established before the first open-source release.

## Responsibilities

- **Coordinator** owns submitted build identities, queue ordering, admission decisions, cancellation state and a bounded local audit. Every admission record corresponds to a real submission. An ordinary foreground command stays under the user's control.
- **Build caller** supplies the working context and receives output and exit status. A timed-out connection can rejoin the same owned request. Explicit cancellation, confirmed owner exit and loss of contact are distinct events.
- **Herder** owns its worker identity, saved report, release and resume. Process ancestry and idle time alone cannot establish that work can be discarded. Other owners can participate when they can make a similarly concrete promise.
- **macOS** supplies pressure signals. Changes in pressure after a decision are observations. A matched comparison is needed to show that the policy made the machine easier to use.

The [design and verification plan](../DESIGN.md) sets the ownership boundaries, the criteria for reusing upstream code, and the proofs required before release.

[Rerun the formal checks and fresh-key counterexample](../design/launch-proof/README.md#reproduce-independently) from a source checkout or unpacked source.

### Why a standalone release comes first

A simple lock can already run two commands in sequence. The v0.1 release earns its place when a real agent times out while waiting, reconnects to the same request, and can still see the result without accidentally launching the build twice. Verify that journey early. Someone using only a terminal must be able to reproduce it before the source release. Herder adds worker reclamation as an optional integration immediately afterward.

## Record progress

On GitHub, open the repository's **Issues** tab for work, dependencies and acceptance evidence. Open **Milestones** from there for release gates. Record the reason for a material decision in its issue and link the pull request that implements it. Close a milestone when its user-facing proof is reproducible.

Keep issue text, examples, and checked-in fixtures suitable for publication from the first commit. Machine-local audits can contain operational details. Share a minimal anonymized excerpt or aggregate result when it answers the question.

## After the first two releases

M6 and M7 address different failures after the standalone release and Herder integration. M6 handles a new build arriving on a busy Mac. M7 explains resource use and observed recovery when work is already resident. Their shared input is explained host pressure, delivered in M5 so Herder can react on an empty queue. Session attribution and the local incident history each have a delivery gate. A menu-bar UI, model-assisted summaries, Docker-specific controls, disk cleanup and blanket process termination are outside the planned milestones.

## Prior art

The design can borrow from [Guardian](https://github.com/jdetle/guardian) for pressure sensing, [AgentTaskScheduler](https://github.com/Natsuki-Kaede/AgentTaskScheduler) for build admission, and [Agent Meter](https://github.com/deadblue22/agent-meter) for session attribution. Evaluate each dependency and its license for the capability actually needed. The existing [Herder](https://github.com/Shaance/herder) worker lifecycle is the first proposed owner integration.
