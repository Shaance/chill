#!/bin/sh
set -eu

: "${TLA2TOOLS:?Set TLA2TOOLS to the absolute path to tla2tools.jar}"
case "$TLA2TOOLS" in
    /*) ;;
    *) printf 'TLA2TOOLS must be an absolute path\n' >&2; exit 1 ;;
esac
printf '%s  %s\n' 936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88 "$TLA2TOOLS" |
    shasum -a 256 -c >/dev/null

java_bin=${JAVA:-java}
output_dir=$(mktemp -d "${TMPDIR:-/tmp}/queue-reservations.XXXXXX")
trap 'rm -rf "$output_dir"' EXIT
trap 'exit 1' HUP INT TERM
cd "$(dirname "$0")"

while IFS='|' read -r name model config expected_exit expected_message; do
    output_file="$output_dir/$name.log"
    status=0
    "$java_bin" -Xmx192m -XX:+UseSerialGC -cp "$TLA2TOOLS" tlc2.TLC \
        -workers 1 -deadlock -metadir "$output_dir/$name" \
        -config "$config" "$model.tla" > "$output_file" 2>&1 || status=$?

    summary=$(awk -v expected="$expected_exit" '
        /^[0-9]+ states generated, [0-9]+ distinct states found/ {
            if ($1 > 0 && $4 > 0 && (expected != 0 || $4 > 1)) print
        }
    ' "$output_file")
    if [ "$status" -ne "$expected_exit" ] || ! grep -Fq "$expected_message" "$output_file" || [ -z "$summary" ]; then
        cat "$output_file" >&2
        printf '%s exited %s (expected %s, %s, and a nonvacuous state count)\n' \
            "$name" "$status" "$expected_exit" "$expected_message" >&2
        exit 1
    fi
    printf '%s (exit %s)\n%s\n' "$name" "$status" "$summary"
done <<'CASES'
legacy-safety|QueueRecovery|safety.cfg|0|No error has been found.
legacy-progress|QueueRecovery|progress.cfg|0|No error has been found.
legacy-unfair-progress|QueueRecovery|unfair-progress.cfg|13|Temporal properties were violated.
legacy-disconnect-mutant|QueueRecovery|disconnect-mutant.cfg|12|Invariant NoOverlappingWork is violated.
legacy-restart-mutant|QueueRecovery|restart-mutant.cfg|12|Invariant NoOverlappingWork is violated.
safe-c1|QueueReservations|reservation-cases/safe-c1.cfg|0|No error has been found.
safe-c2|QueueReservations|reservation-cases/safe-c2.cfg|0|No error has been found.
refines-c1|QueueReservations|reservation-cases/refines-c1.cfg|0|No error has been found.
progress-c1|QueueReservations|reservation-cases/progress-c1.cfg|0|No error has been found.
progress-c2|QueueReservations|reservation-cases/progress-c2.cfg|0|No error has been found.
first-pressure-safety|QueueReservationsFirstGrant|reservation-cases/first-pressure-safety.cfg|0|No error has been found.
first-pressure|QueueReservationsFirstGrant|reservation-cases/first-pressure.cfg|0|No error has been found.
first-pressure-witness|QueueReservationsFirstGrant|reservation-cases/first-pressure-witness.cfg|12|Invariant NeverThirdGrantAtWarning is violated.
first-pressure-bypass|QueueReservationsFirstGrant|reservation-cases/first-pressure-bypass.cfg|13|Action property CriticalBlocksFirstGrant is violated.
first-pressure-normal-only|QueueReservationsFirstGrant|reservation-cases/first-pressure-normal-only.cfg|13|Temporal properties were violated.
drop-held|QueueReservations|reservation-cases/drop-held.cfg|12|Invariant ReservationsRepresentUnresolved is violated.
skip-head|QueueReservations|reservation-cases/skip-head.cfg|12|Invariant FIFO is violated.
small-unfamiliar|QueueReservations|reservation-cases/small-unfamiliar.cfg|12|Invariant UnfamiliarExclusive is violated.
stale-healthy|QueueReservations|reservation-cases/stale-healthy.cfg|13|Action property OverlapNeedsFreshHeadroom is violated.
can-overlap|QueueReservations|reservation-cases/can-overlap.cfg|12|Invariant NeverOverlap is violated.
missing-healthy|QueueReservations|reservation-cases/missing-healthy.cfg|13|Action property OverlapNeedsFreshHeadroom is violated.
skip-cooldown|QueueReservations|reservation-cases/skip-cooldown.cfg|13|Action property OverlapNeedsFreshHeadroom is violated.
fair-held-witness|QueueReservations|reservation-cases/fair-held-witness.cfg|13|Temporal properties were violated.
fair-no-headroom-witness|QueueReservations|reservation-cases/fair-no-headroom-witness.cfg|13|Temporal properties were violated.
serial-only|QueueReservations|reservation-cases/serial-only.cfg|13|Temporal properties were violated.
never-reconcile|QueueReservations|reservation-cases/never-reconcile.cfg|13|Temporal properties were violated.
ignore-held|QueueReservations|reservation-cases/ignore-held.cfg|13|Action property HeldBlocksGrant is violated.
ignore-held-progress|QueueReservations|reservation-cases/ignore-held-progress.cfg|0|No error has been found.
release-on-exit|QueueReservations|reservation-cases/release-on-exit.cfg|13|Action property ReleaseNeedsEvidence is violated.
cool-on-stale|QueueReservations|reservation-cases/cool-on-stale.cfg|13|Action property CooldownOnlyFreshSamples is violated.
profile-safety|QueueReservationsProfile|profile-cases/MCProfileSafety.cfg|0|No error has been found.
profile-interactive|QueueReservationsProfile|profile-cases/MCProfileInteractive.cfg|0|No error has been found.
profile-no-estimate|QueueReservationsProfile|profile-cases/MCProfileNoEstimate.cfg|0|No error has been found.
profile-witness|QueueReservationsProfile|profile-cases/MCProfileWitness.cfg|12|Invariant NeverBothOrdinary is violated.
profile-stale-free-slot|QueueReservationsProfile|profile-cases/MCProfileStaleFreeSlot.cfg|12|Invariant NeverStaleWithFreeSlot is violated.
profile-missing-free-slot|QueueReservationsProfile|profile-cases/MCProfileMissingFreeSlot.cfg|12|Invariant NeverMissingWithFreeSlot is violated.
profile-pressure-witness|QueueReservationsProfile|profile-cases/MCProfilePressureWitness.cfg|12|Invariant NeverBothUnderPressure is violated.
profile-c1-witness|QueueReservationsProfile|profile-cases/MCProfileC1Witness.cfg|12|Invariant NeverBothAfterC1Restart is violated.
profile-stale-mutant|QueueReservationsProfile|profile-cases/MCProfileStaleMutant.cfg|12|Invariant NoBadTimelineGrant is violated.
profile-missing-mutant|QueueReservationsProfile|profile-cases/MCProfileMissingMutant.cfg|12|Invariant NoBadTimelineGrant is violated.
profile-estimate-mutant|QueueReservationsProfile|profile-cases/MCProfileEstimateMutant.cfg|13|Action property NoGrantWithoutConfiguredEstimate is violated.
profile-revoke-mutant|QueueReservationsProfile|profile-cases/MCProfileRevokeMutant.cfg|13|Action property PressurePreservesReservations is violated.
profile-third-mutant|QueueReservationsProfile|profile-cases/MCProfileThirdMutant.cfg|12|Invariant NoThird is violated.
profile-timeline-safety|QueueReservationsProfile|profile-cases/MCProfileTimelineSafety.cfg|0|No error has been found.
profile-next-after-pressure|QueueReservationsProfile|profile-cases/MCProfileNextAfterPressure.cfg|12|Invariant NeverNextAfterPressure is violated.
profile-c1-fresh-slot|QueueReservationsProfile|profile-cases/MCProfileC1FreshSlot.cfg|12|Invariant NeverFreshC1AfterA is violated.
profile-no-incumbent-estimate|QueueReservationsProfile|profile-cases/MCProfileNoIncumbentEstimate.cfg|0|No error has been found.
profile-incumbent-estimate-mutant|QueueReservationsProfile|profile-cases/MCProfileIncumbentEstimateMutant.cfg|13|Action property NoGrantWithoutConfiguredEstimate is violated.
profile-scratch-mutant|QueueReservationsProfile|profile-cases/MCProfileScratchMutant.cfg|13|Action property NoGrantOnIsolatedBudgetFailure is violated.
profile-cpu-mutant|QueueReservationsProfile|profile-cases/MCProfileCpuMutant.cfg|13|Action property NoGrantOnIsolatedBudgetFailure is violated.
profile-paging-mutant|QueueReservationsProfile|profile-cases/MCProfilePagingMutant.cfg|13|Action property NoGrantOnIsolatedBudgetFailure is violated.
profile-elevated-free-slot|QueueReservationsProfile|profile-cases/MCProfileElevatedFreeSlot.cfg|12|Invariant NeverElevatedWithFreeSlot is violated.
profile-pressure-bypass-mutant|QueueReservationsProfile|profile-cases/MCProfilePressureBypassMutant.cfg|12|Invariant NoBadTimelineGrant is violated.
CASES
