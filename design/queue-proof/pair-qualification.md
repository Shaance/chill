# Pair qualification for a second grant

This is a bounded design extension of `QueueReservations.tla`. The 25 prior reservation cases and the legacy oracle remain on their original bytes. The extension has no Rust caller. The scheduler was serial when this model was written. The current opt-in uses the separate profile model.

## Seed and inputs

The seed is State 4 in the reviewed base's `can-overlap` trace. The full solver log SHA-256 is `5a1aecfcceaf8de554ff38bdf55622e8fc1b2e2ba95274305ba902fd5287d9e9`. The [six-state excerpt](pair-cases/base-seed-trace.txt) preserves the original state text and carries SHA-256 `6ba5699a283b5837eb78f2817de52c202068bddccecb502481f95878604130fa`. The checked base grants and spawns job 1, then observes fresh healthy paging. At the seed, job 1 is running and reserved. Jobs 2 and 3 are queued. The base authorizes job 2 next. The G10 fixture starts at the base warning successor of State 4 and keeps that fixture from observing fresh paging.

Class keys are distinct from the base Known/Unfamiliar weights and from a per-attempt identity. A second grant requires enrollment for the exact unordered class pair, a matching current record, live readings inside its recorded envelope, and the base paging/hold/FIFO conditions. Missing and stale facts leave the second request queued. An empty slot still grants by the original single-slot rule.

| Fixture | First failing fact |
| --- | --- |
| G1 | `noRecord` |
| G2 | `wrongPair` |
| G3 | `wrongHost` |
| G4 | `staleEpoch` |
| G5 | `expired` |
| G6 | `buildChanged` |
| G7 | `liveUnknown` |
| G8 | `outsideEnvelope` |
| G9 | `notEnrolled` |
| G10 | `paging` |
| G+ | `ok` |

The first-failure property concerns the original pair while job 2 is at its fixture admission boundary. Once the base updates paging, the comparison applies only when that fixture's paging premise still holds. Host and qualification epoch mismatches are static fixtures. Base scheduler restart invalidates the paging sample, but this slice models no dynamic host or qualification-epoch transition. These synthetic tags supply no measured host envelope or numeric memory budget.

## Lifecycle cases

The dynamic fixture can degrade the reading, builds or record while two reservations still exist. Its no-revoke property detects independent changes to evidence variables and requires the outstanding reservations to remain intact. Actual lifecycle transitions still follow the base, and only reconciliation can remove a reservation with authoritative evidence. After job 1 is reconciled, the fixture can supply a record for the exact next pair with job 2 still running. The outside reading still blocks job 3. Changing only that reading to the qualified value permits its grant.

Weak fairness applies to the actual extended head-grant, reconcile and usable-spawn actions. Overlap progress assumes the up scheduler, live first reservation, no held owner, queued head and eligible inputs continue to allow the second grant. Serial progress assumes sustained available capacity after authoritative settlement and takes no pair evidence as a premise. Neither assumes the environment will recover. The serial property is included for all static input cases. The configuration starts from the seed and does not exhaust the extension from base Init.

## Reproduce the checks

From this directory, the cheap source check binds the base, oracle, seed excerpt and case definitions without running TLA+.

```sh
python3 -B check-pair-source.py
```

If the full base log is available, append `--full-trace /path/to/can-overlap.log` to bind the excerpt to that solver run. This structural check verifies the direct key-only eligibility definitions and configuration wiring. It provides no solver, state-space, liveness, or implementation result.

The case matrix uses the same Java 17 and pinned TLC 2.19 as [the base verification](reservations.md#rerun). The command below runs one selected case. Use a fresh metadir per case.

```sh
printf '%s  %s\n' 936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88 "$TLA2TOOLS" |
  shasum -a 256 -c
scratch=$(mktemp -d)
"${JAVA:-java}" -XX:+UseSerialGC -Xmx192m -cp "$TLA2TOOLS" tlc2.TLC \
  -workers 1 -deadlock -metadir "$scratch" \
  -config pair-cases/MCPairGate.cfg QueueReservationsPair.tla
```

| Configuration | Required solver result |
| --- | --- |
| MCPairGate | Pass type, representation, capacity, FIFO, reasons, release and action gates. Projected steps follow the unchanged base or stutter. |
| MCPairStaticProgress | Pass conditional serial progress for every input case. |
| MCPairWitness | Violate `NeverExactSecond` under G+, with both reservations present. |
| MCPairDynamic | Pass no-revoke, outside-envelope hold, release, projection and conditional progress. |
| MCPairBothOutsideWitness | Violate `NeverBothWhileOutside`, with two existing reservations and a degraded reading. |
| MCPairNextOutsideWitness | Violate `NeverExactNextPairOutside`, with one active job and an exact next-pair record whose reading still blocks its grant. |
| MCPairNextRecoveredWitness | Violate `NeverNextPairRecovered`, with the recovered exact next pair and both reservations. |
| MCPairBase | Violate `SecondGrantExact` when the original healthy-only branch bypasses a qualification input. |
| MCPairNoHost | Violate `SecondGrantExact` under G3. |
| MCPairUnknownInside | Violate `SecondGrantExact` under G7. |
| MCPairRevoke | Violate `NoRevokeOnEvidence` when deterioration drops a reservation. |
| MCPairSerialWitness | Pass the deliberately false positive reachability target because no overlap is reached. The missing witness kills this mutant. |
| MCPairSerialProgress | Violate `ProgressWithExactPair` with stable qualifying inputs and no second grant. |

Solver results for this projection remain pending. Capacity qualification, envelope freshness and physical headroom remain separate from these model properties.
