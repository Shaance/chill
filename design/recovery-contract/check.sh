#!/bin/sh
set -eu

: "${TLA2TOOLS:?Set TLA2TOOLS to the absolute path to tla2tools.jar (TLC 2.19)}"
java_bin=${JAVA:-java}
expected_sha=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
actual_sha=$(shasum -a 256 "$TLA2TOOLS")
if [ "${actual_sha%% *}" != "$expected_sha" ]; then
    printf 'Unexpected tla2tools.jar checksum: %s\n' "$actual_sha" >&2
    exit 1
fi

scratch=$(mktemp -d "${TMPDIR:-/tmp}/recovery-contract.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
trap 'exit 1' HUP INT TERM
model_dir=$(dirname "$0")
cp "$model_dir/RecoveryContract.tla" "$model_dir/OwnedGroup.tla" "$model_dir/RecoverySleep.tla" "$scratch/"
cd "$scratch"

run() {
    name=$1
    mutation=$2
    check_names=$3
    expected_status=$4
    expected_message=$5
    check_kind=${6:-INVARIANT}
    spec=${7:-Spec}
    extra_checks=${8:-}
    {
        printf 'SPECIFICATION %s\nCHECK_DEADLOCK FALSE\n' "$spec"
        if [ "$model" = RecoverySleep ]; then
            printf 'CONSTANT MaxSleeps = 2\nCONSTANT FreeOnWake = %s\n' "$mutation"
        else
            printf 'CONSTANT Mutation = "%s"\n' "$mutation"
        fi
        printf '%s %s\n' "$check_kind" "$check_names"
        if [ -n "$extra_checks" ]; then
            printf '%s\n' "$extra_checks"
        fi
    } > "$name.cfg"

    status=0
    "$java_bin" -Xmx256m -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC \
        -workers 1 -fp 0 -lncheck final -metadir "$name" -config "$name.cfg" "$model.tla" \
        > "$name.log" 2>&1 || status=$?
    summary=$(sed -n '/^[0-9][0-9,]* states generated/p' "$name.log")
    if [ "$status" -ne "$expected_status" ] || ! grep -Fq "$expected_message" "$name.log" || [ -z "$summary" ]; then
        cat "$name.log" >&2
        printf '%s exited %s (expected %s, %s and a state count)\n' \
            "$name" "$status" "$expected_status" "$expected_message" >&2
        return 1
    fi
    printf '\n%s\n%s\n' "$name" "$summary"
    sed -n '/^State [0-9][0-9]*:/p; /^Back to state [0-9][0-9]*:/p; /^Stuttering/p' "$name.log"
}

violates() {
    run "$1" "$2" "$3" 12 "Invariant $3 is violated."
}

model=RecoveryContract
run stable Stable 'AutomaticReleaseIsProven OperatorReleaseMatchesConfirmation ReleaseProvenanceIsImmutable OverlapHasOperatorAudit BRetainsGrant ResultIsAuthentic OneLaunch' 0 'No error has been found.'
violates operator-overlap Stable NoOperatorOverlap
violates operator-unknown-and-replay Stable NoManualUnknownAfterRestart
violates owner-fence Stable NoOwnerFenceRelease
violates verified-reboot Stable NoRebootRelease
violates result-while-held Stable NoKnownResultWhileHeld
violates wrong-confirmation-rejected Stable NoWrongConfirmationRejected
violates restored-contact-rejects-pending Stable NoRestoredContactRejectsPending
violates confirmation-lost-on-crash Stable NoConfirmationLostOnCrash
violates stale-response-then-fresh-commit Stable NoStaleResponseThenFreshCommit
violates late-response-discarded-while-free Stable NoResponseDiscardedWhileFree
violates original-result-after-release Stable NoLateOriginalResult
violates hint-releases-mutant HintReleases AutomaticReleaseIsProven
violates unrelated-receipt-mutant UnrelatedReceipt AutomaticReleaseIsProven
violates unverified-boot-mutant UnverifiedBoot AutomaticReleaseIsProven
violates wrong-target-mutant WrongTarget OperatorReleaseMatchesConfirmation
violates grant-only-mutant GrantOnly OperatorReleaseMatchesConfirmation
violates contact-restored-mutant CommitWhileReachable OperatorReleaseMatchesConfirmation
violates hint-confirms-mutant HintConfirms OperatorReleaseMatchesConfirmation
violates unaudited-mutant Unaudited ReleaseProvenanceIsImmutable
violates free-slot-confirmation-mutant FreeSlotConfirmation ReleaseProvenanceIsImmutable
violates late-confirmation-mutant LateConfirmation BRetainsGrant
violates lost-audit-mutant LostAudit ReleaseProvenanceIsImmutable
violates fabricated-success-mutant InventSuccess ResultIsAuthentic
violates replay-mutant Replay OneLaunch
run conditional-progress Stable 'AutomaticProgress OperatorProgress OfferProgress' 0 'No error has been found.' PROPERTY FairSpec
run automatic-hold-mutant AutomaticHold AutomaticProgress 13 'Temporal properties were violated.' PROPERTY FairSpec
run operator-hold-mutant OperatorHold OperatorProgress 13 'Temporal properties were violated.' PROPERTY FairSpec
run no-offer-mutant NoOffer OfferProgress 13 'Temporal properties were violated.' PROPERTY FairSpec

model=OwnedGroup
run owned-group Stable 'NoUnauthorizedTerm NoForeignTerm TermAtMostOnce ReleaseAfterQuiescence ReleaseWithOwnerAndCaptures' 0 'No error has been found.'
violates owned-group-recovery-witness Stable NoRecoveryAfterMiss
violates signal-after-reap-mutant CachedAfterReap NoForeignTerm
violates signal-after-owner-loss-mutant CachedAfterLoss NoForeignTerm
violates repeated-term-mutant RepeatTerm TermAtMostOnce
violates empty-membership-mutant TrustScan ReleaseAfterQuiescence


model=RecoverySleep
run sleep-stable FALSE 'RecoverySafety NoSuccessorWithoutObservation' 0 'No error has been found.' \
    INVARIANT FairSpec 'PROPERTY RefinesRecovery AwakeProgress'
violates sleep-same-boot-rejoin FALSE NoSameBootRejoinReceipt
violates sleep-verified-reboot FALSE NoVerifiedRebootDuringSuspend
run sleep-wrong-wake-projection TRUE RefinesRecovery 13 'Error: Action property' PROPERTY
violates sleep-wrong-wake-successor TRUE NoSuccessorWithoutObservation
violates sleep-wrong-wake-overlap TRUE WakeCannotCauseOverlap
run sleep-unfair FALSE AwakeProgress 13 'Temporal properties were violated.' PROPERTY

# The named state/action traces distinguish the intended mechanism from an
# unrelated failure that merely has the same TLC verdict.
grep -Fq '<FullWake ' sleep-same-boot-rejoin.log
grep -Fq 'witness = "same owner rejoined"' sleep-same-boot-rejoin.log
grep -Fq 'witness = "receipt after rejoin"' sleep-same-boot-rejoin.log
grep -Fq '<RebootDuringSuspend ' sleep-verified-reboot.log
grep -Fq 'witness = "suspended with A held"' sleep-verified-reboot.log
grep -Fq 'witness = "reboot while suspended with A held"' sleep-verified-reboot.log
grep -Fq 'method |-> "verified reboot"' sleep-verified-reboot.log
for name in sleep-wrong-wake-projection sleep-wrong-wake-successor sleep-wrong-wake-overlap; do
    grep -Fq '<FullWake ' "$name.log"
done
