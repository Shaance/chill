# LaunchRetry

TLC reached 23 states and 29 steps. The chart draws 9 states and 12 arrows.
The chart does not draw 10 steps that stay in one chart state.

## AtMostOneLaunch breaks
The shortest path has 6 steps:
0. Build requested
1. Record grant: Durable grant recorded
2. Launch: Build launched
3. Lose contact: Contact lost after launch
4. Retry: Caller retries after launch
5. Record grant: Durable grant recorded
6. Launch: Same build launched twice

## Rules that hold
NoDeadlock


```mermaid
---
title: "One build request across a lost acknowledgement"
---
stateDiagram-v2
  state "Legend" as legend {
    lg0: Breaks AtMostOneLaunch
    lg1: Path to the AtMostOneLaunch bug
  }
  class lg0 breaks
  class lg1 bugPath
  s0: Build requested
  s1: Durable grant recorded
  s2: Contact lost before launch
  s3: Build launched
  s4: Launch confirmed
  s5: Contact lost after launch
  s6: Caller retries after launch
  s7: Same build launched twice
  s8: Outcome unknown, inspect
  [*] --> s0
  s0 --> s1: Record grant
  s1 --> s2: Lose contact
  s1 --> s3: Launch
  s2 --> s0: Retry
  s3 --> s4: Confirm
  s3 --> s5: Lose contact
  s5 --> s6: Retry
  s6 --> s1: Record grant
  s1 --> s5: Lose contact
  s1 --> s7: Launch
  s0 --> s8: Find spent grant
  s6 --> s8: Find spent grant
  classDef breaks fill:#ffecee,stroke:#e72e3b,stroke-width:2.5px,color:#cd2834
  class s0 bugPath
  class s1 bugPath
  class s3 bugPath
  class s5 bugPath
  class s6 bugPath
  class s7 breaks
  class s7 bugPath
```
