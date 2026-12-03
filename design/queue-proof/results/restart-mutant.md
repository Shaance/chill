# QueueRecovery

TLC reached 312 states and 1292 steps. The chart draws 15 states and 30 arrows.
The chart does not draw 1051 steps that stay in one chart state.

## NoOverlappingWork breaks
The shortest path has 6 steps:
0. Both requests queued
1. Record A's grant: A has the grant
2. Scheduler crashes: A has the grant
3. Scheduler restarts: A unresolved, slot empty
4. Record B's grant: B has the grant while A is unresolved
5. Start A: B has the grant while A runs
6. Start B: Both builds running

## Rules that hold
NoDeadlock
