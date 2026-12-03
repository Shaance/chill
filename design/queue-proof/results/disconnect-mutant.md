# QueueRecovery

TLC reached 312 states and 1292 steps. The chart draws 15 states and 31 arrows.
The chart does not draw 1048 steps that stay in one chart state.

## NoOverlappingWork breaks
The shortest path has 5 steps:
0. Both requests queued
1. Record A's grant: A has the grant
2. A's caller disconnects: A unresolved, slot empty
3. Record B's grant: B has the grant while A is unresolved
4. Start A: B has the grant while A runs
5. Start B: Both builds running

## Rules that hold
NoDeadlock
