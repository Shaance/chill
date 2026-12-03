# LaunchRetry

TLC reached 10 states and 12 steps. The chart draws 8 states and 9 arrows.
The chart does not draw 3 steps that stay in one chart state.

## Rules that hold
AtMostOneLaunch, NoDeadlock


```mermaid
---
title: "One build request across a lost acknowledgement"
---
stateDiagram-v2
  s0: Build requested
  s1: Durable grant recorded
  s2: Contact lost before launch
  s3: Build launched
  s4: Launch confirmed
  s5: Contact lost after launch
  s6: Outcome unknown, inspect
  s7: Caller retries after launch
  [*] --> s0
  s0 --> s1: Record grant
  s1 --> s2: Lose contact
  s1 --> s3: Launch
  s2 --> s0: Retry
  s3 --> s4: Confirm
  s3 --> s5: Lose contact
  s0 --> s6: Find spent grant
  s5 --> s7: Retry
  s7 --> s6: Find spent grant
```
