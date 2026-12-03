---- MODULE RecoveryContract ----
EXTENDS Naturals

CONSTANT Mutation
VARIABLES execution, coordinator, ledger, firstRelease

vars == <<execution, coordinator, ledger, firstRelease>>

\* A and OldA stand for distinct grant identities, including their issuance context.
A == "A"
B == "B"
Confirmation(target, offer, source) == [target |-> target, offer |-> offer, source |-> source]
NoConfirmation == Confirmation("none", 0, "none")
NoAudit == [response |-> NoConfirmation, activeOfferAtCommit |-> 0, ownerUnavailable |-> FALSE]
OperatorAudit(response, activeOffer, ownerUnavailable) ==
    [response |-> response, activeOfferAtCommit |-> activeOffer, ownerUnavailable |-> ownerUnavailable]
ValidOperatorAudit(audit) ==
    /\ audit.response.source = "operator confirmation" /\ audit.ownerUnavailable
    /\ audit.response.target = A /\ audit.response.offer # 0
    /\ audit.response.offer = audit.activeOfferAtCommit
Settlement(method, reading, audit) == [method |-> method, reading |-> reading, audit |-> audit]
Held == Settlement("held", "none", NoAudit)

Init ==
    /\ execution = [ownerAvailable |-> TRUE, boot |-> "old", work |-> "launch possible",
                    starts |-> 0, result |-> "unknown", authenticatedResult |-> "unknown",
                    lateOriginalResult |-> FALSE]
    /\ coordinator = [up |-> TRUE, bootReading |-> "none", hint |-> "none",
                      activeOffer |-> 0, lastOffer |-> 0, issued |-> {},
                      pending |-> NoConfirmation, rejected |-> "none", recovery |-> "idle"]
    /\ \E registered \in BOOLEAN:
        ledger = [hasLocalBootIdentity |-> registered, receipt |-> "none",
                  outcome |-> "unknown", settlement |-> Held, slot |-> A, b |-> "waiting"]
    /\ firstRelease = Held

\* An in-flight launch can complete after loss of the owner or coordinator.
LaunchA ==
    /\ execution.work = "launch possible"
    /\ execution' = [execution EXCEPT !.work = "leader running", !.starts = @ + 1]
    /\ UNCHANGED <<coordinator, ledger, firstRelease>>

LeaderExits ==
    /\ execution.work = "leader running"
    /\ \E outcome \in {"success", "failure"}, work \in {"descendants running", "quiescent"}:
        execution' = [execution EXCEPT !.work = work, !.result = outcome]
    /\ UNCHANGED <<coordinator, ledger, firstRelease>>

CloseWork ==
    /\ execution.work \in {"descendants running", "launch possible"}
    /\ execution' = [execution EXCEPT !.work = "quiescent"]
    /\ UNCHANGED <<coordinator, ledger, firstRelease>>

\* The owner's durable result can predate quiescence. It belongs to A.
RecordOriginalResult ==
    /\ execution.boot = "old" /\ execution.result # "unknown"
    /\ ledger.outcome = "unknown"
    /\ ledger' = [ledger EXCEPT !.outcome = execution.result]
    /\ execution' = [execution EXCEPT !.authenticatedResult = execution.result,
                     !.lateOriginalResult = (ledger.settlement # Held)]
    /\ UNCHANGED <<coordinator, firstRelease>>

SaveOwnerReceipt ==
    /\ execution.boot = "old" /\ execution.work = "quiescent" /\ ledger.receipt # A
    /\ ledger' = [ledger EXCEPT !.receipt = A]
    /\ UNCHANGED <<execution, coordinator, firstRelease>>

ReceiveUnrelatedReceipt ==
    /\ ledger.receipt = "none"
    /\ ledger' = [ledger EXCEPT !.receipt = "OldA"]
    /\ UNCHANGED <<execution, coordinator, firstRelease>>

\* Contact with an owner is independent of registered work and its durable evidence.
LoseOwnerContact ==
    /\ execution.ownerAvailable
    /\ execution' = [execution EXCEPT !.ownerAvailable = FALSE]
    /\ UNCHANGED <<coordinator, ledger, firstRelease>>

RestoreOwnerContact ==
    /\ ~execution.ownerAvailable /\ execution.boot = "old"
    /\ execution' = [execution EXCEPT !.ownerAvailable = TRUE]
    /\ coordinator' = [coordinator EXCEPT !.activeOffer = 0]
    /\ UNCHANGED <<ledger, firstRelease>>

\* Offer identities are never reused. Responses issued to the transport can
\* survive loss of the coordinator's active offer or delivered message.
Offline ==
    [coordinator EXCEPT !.up = FALSE, !.bootReading = "none", !.hint = "none",
     !.activeOffer = 0, !.pending = NoConfirmation, !.rejected = "none", !.recovery = "idle"]

CrashCoordinator ==
    /\ coordinator.up
    /\ coordinator' = [Offline EXCEPT !.recovery =
                         IF coordinator.pending.target = A THEN "dropped response" ELSE "idle"]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

RestartCoordinator ==
    /\ ~coordinator.up
    /\ ledger' = IF Mutation = "LostAudit"
                 THEN [ledger EXCEPT !.settlement.audit = NoAudit] ELSE ledger
    /\ coordinator' = [coordinator EXCEPT !.up = TRUE, !.recovery =
                         IF ledger'.settlement.audit # NoAudit THEN "restored audit" ELSE "idle"]
    /\ UNCHANGED <<execution, firstRelease>>

\* Work and future launch from the old boot are both gone after a real local reboot.
RebootLocalHost ==
    /\ execution.boot = "old"
    /\ execution' = [execution EXCEPT !.boot = "new", !.ownerAvailable = FALSE, !.work = "quiescent"]
    /\ coordinator' = Offline
    /\ UNCHANGED <<ledger, firstRelease>>

InspectBoot ==
    /\ coordinator.up
    /\ \E reading \in {execution.boot, "other host", "stale local boot"}:
        coordinator' = [coordinator EXCEPT !.bootReading = reading]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

RecordHint(hint) ==
    /\ coordinator.up
    /\ coordinator' = [coordinator EXCEPT !.hint = hint]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

ObserveHint == RecordHint("timeout, missing PID or caller disconnect")
Recheck ==
    /\ coordinator.up
    /\ coordinator' = [coordinator EXCEPT !.hint = "recheck", !.pending =
         IF Mutation = "HintConfirms" /\ coordinator.activeOffer # 0 /\ @ = NoConfirmation
         THEN Confirmation(A, coordinator.activeOffer, "recheck") ELSE @]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

FreshRebootEvidence == ledger.hasLocalBootIdentity /\ coordinator.bootReading = "new"
AutomaticEvidence == ledger.receipt = A \/ FreshRebootEvidence

Unresolved == ledger.slot = A /\ ledger.settlement = Held
ConfirmationContextMatches ==
    /\ Unresolved /\ ~execution.ownerAvailable /\ coordinator.pending.target = A
    /\ coordinator.activeOffer # 0 /\ coordinator.pending.offer = coordinator.activeOffer

AcceptableConfirmation ==
    ConfirmationContextMatches /\ coordinator.pending.source = "operator confirmation"

OfferEligible ==
    coordinator.up /\ Unresolved /\ ~execution.ownerAvailable /\ coordinator.lastOffer < 2

OfferAttestation ==
    /\ OfferEligible /\ coordinator.activeOffer = 0 /\ Mutation # "NoOffer"
    /\ coordinator' = [coordinator EXCEPT !.lastOffer = @ + 1, !.activeOffer = coordinator.lastOffer + 1]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

ConfirmOffer ==
    /\ coordinator.up /\ Unresolved /\ ~execution.ownerAvailable
    /\ coordinator.activeOffer # 0 /\ coordinator.activeOffer \notin coordinator.issued
    /\ coordinator' = [coordinator EXCEPT !.issued = @ \cup {coordinator.activeOffer}]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

\* Each explicit confirmation may be delayed or redelivered. Other responses
\* represent previously issued messages for another grant.
ReceiveOperatorConfirmation ==
    /\ coordinator.up /\ coordinator.pending = NoConfirmation
    /\ \E response \in {Confirmation(A, offer, "operator confirmation") : offer \in coordinator.issued}
                       \cup {Confirmation("OldA", 0, "operator confirmation"),
                             Confirmation(B, 0, "operator confirmation")}:
        coordinator' = [coordinator EXCEPT !.pending = response]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

DiscardConfirmation ==
    /\ coordinator.up /\ coordinator.pending # NoConfirmation /\ ~AcceptableConfirmation
    /\ coordinator' = [coordinator EXCEPT !.pending = NoConfirmation, !.rejected =
       CASE coordinator.pending.target = A /\ ledger.slot = B -> "A while B holds grant"
         [] coordinator.pending.target = A /\ ledger.slot = "free" -> "A while slot is free"
         [] coordinator.pending.target = A /\ Unresolved /\ execution.ownerAvailable -> "A on restored contact"
         [] coordinator.pending.target = A /\ Unresolved /\ coordinator.activeOffer # 0
             /\ coordinator.pending.offer # coordinator.activeOffer -> "A for retired offer"
         [] OTHER -> coordinator.pending.target]
    /\ UNCHANGED <<execution, ledger, firstRelease>>

ReleaseRecord(settlement) ==
    [ledger EXCEPT !.slot = "free", !.settlement = settlement,
        !.outcome = IF Mutation = "InventSuccess" /\ settlement.method = "operator confirmation"
                       /\ @ = "unknown" THEN "success" ELSE @]

CommitRelease(settlement) ==
    /\ ledger' = ReleaseRecord(
         IF Mutation = "Unaudited" /\ settlement.method = "operator confirmation"
         THEN [settlement EXCEPT !.audit = NoAudit] ELSE settlement)
    /\ firstRelease' = IF firstRelease = Held THEN settlement ELSE firstRelease

ReleaseAutomatically ==
    /\ coordinator.up /\ Unresolved /\ Mutation # "AutomaticHold"
    /\ \/ /\ ledger.receipt = A
          /\ CommitRelease(Settlement("owner receipt", "none", NoAudit))
       \/ /\ FreshRebootEvidence
          /\ CommitRelease(Settlement("verified reboot", coordinator.bootReading, NoAudit))
       \/ /\ Mutation = "HintReleases" /\ coordinator.hint = "recheck"
          /\ CommitRelease(Settlement("owner receipt", "none", NoAudit))
       \/ /\ Mutation = "UnrelatedReceipt" /\ ledger.receipt # "none"
          /\ CommitRelease(Settlement("owner receipt", "none", NoAudit))
       \/ /\ Mutation = "UnverifiedBoot"
          /\ coordinator.bootReading \notin {"none", "old"}
          /\ CommitRelease(Settlement("verified reboot", coordinator.bootReading, NoAudit))
    /\ UNCHANGED <<execution, coordinator>>

\* The release and audit are one durable write. firstRelease is proof history
\* for both automatic and operator decisions.
CommitOperatorRelease ==
    /\ coordinator.up /\ Mutation # "OperatorHold"
    /\ \/ AcceptableConfirmation
       \/ /\ Mutation = "WrongTarget" /\ Unresolved /\ ~execution.ownerAvailable
          /\ coordinator.pending.target \in {"OldA", B}
       \/ /\ Mutation = "GrantOnly" /\ Unresolved /\ ~execution.ownerAvailable
          /\ coordinator.activeOffer # 0 /\ coordinator.pending.target = A
       \/ /\ Mutation = "CommitWhileReachable" /\ Unresolved /\ execution.ownerAvailable
          /\ coordinator.pending.target = A /\ coordinator.pending.offer = coordinator.lastOffer
       \/ /\ Mutation = "HintConfirms" /\ ConfirmationContextMatches
          /\ coordinator.pending.source = "recheck"
       \/ /\ Mutation = "FreeSlotConfirmation" /\ ledger.slot = "free" /\ coordinator.pending.target = A
       \/ /\ Mutation = "LateConfirmation" /\ ledger.slot = B /\ coordinator.pending.target = A
    /\ LET audit == OperatorAudit(coordinator.pending, coordinator.activeOffer, ~execution.ownerAvailable) IN
        CommitRelease(Settlement("operator confirmation", "none", audit))
    /\ coordinator' = [coordinator EXCEPT !.activeOffer = 0, !.pending = NoConfirmation]
    /\ UNCHANGED execution

GrantB ==
    /\ coordinator.up /\ ledger.slot = "free" /\ ledger.b = "waiting"
    /\ ledger' = [ledger EXCEPT !.slot = B, !.b = "granted"]
    /\ UNCHANGED <<execution, coordinator, firstRelease>>

LaunchB ==
    /\ coordinator.up /\ ledger.slot = B /\ ledger.b = "granted"
    /\ ledger' = [ledger EXCEPT !.b = "running"]
    /\ UNCHANGED <<execution, coordinator, firstRelease>>

\* A resubmission with the same key reads its outcome. The mutant reopens launch.
ResubmitA ==
    /\ coordinator.up /\ ledger.settlement.method = "operator confirmation"
    /\ ledger.outcome = "unknown" /\ execution.work = "quiescent" /\ execution.starts = 1
    /\ execution' = IF Mutation = "Replay"
                    THEN [execution EXCEPT !.work = "launch possible"] ELSE execution
    /\ UNCHANGED <<coordinator, ledger, firstRelease>>

Next ==
    \/ LaunchA \/ LeaderExits \/ CloseWork \/ RecordOriginalResult \/ SaveOwnerReceipt
    \/ ReceiveUnrelatedReceipt \/ LoseOwnerContact \/ RestoreOwnerContact
    \/ CrashCoordinator \/ RestartCoordinator
    \/ RebootLocalHost \/ InspectBoot \/ ObserveHint \/ Recheck
    \/ OfferAttestation \/ ConfirmOffer \/ ReceiveOperatorConfirmation
    \/ DiscardConfirmation \/ ReleaseAutomatically \/ CommitOperatorRelease
    \/ GrantB \/ LaunchB \/ ResubmitA

Spec == Init /\ [][Next]_vars

Method == ledger.settlement.method
OperatorReleased == Method = "operator confirmation"
BStarted == ledger.b = "running"

AutomaticReleaseIsProven ==
    CASE Method = "owner receipt" -> ledger.receipt = A /\ execution.work = "quiescent"
      [] Method = "verified reboot" ->
           /\ ledger.hasLocalBootIdentity /\ execution.boot = "new"
           /\ ledger.settlement.reading = "new" /\ execution.work = "quiescent"
      [] OTHER -> TRUE

OperatorReleaseMatchesConfirmation ==
    OperatorReleased => ValidOperatorAudit(ledger.settlement.audit)

ReleaseProvenanceIsImmutable == ledger.settlement = firstRelease

OverlapHasOperatorAudit ==
    (BStarted /\ execution.work \in {"leader running", "descendants running"})
        => ValidOperatorAudit(ledger.settlement.audit)

BRetainsGrant == ledger.b # "waiting" => ledger.slot = B

ResultIsAuthentic ==
    ledger.outcome = execution.authenticatedResult

OneLaunch == execution.starts <= 1

\* Omit unrelated hints, mismatched response targets, and known result values.
\* Every fair action preserves this projection in the progress runs.
ProgressProjection ==
    /\ coordinator.hint = "none"
    /\ coordinator.pending.target \in {"none", A}
    /\ execution.result = "unknown"

\* B remains queued and runnable. Availability of evidence or a response is
\* a premise, not a fairness assumption. A consumed response leaves a settlement.
FairSpec ==
    Init /\ [][Next /\ ProgressProjection']_vars
         /\ WF_vars(ReleaseAutomatically) /\ WF_vars(CommitOperatorRelease)
         /\ WF_vars(OfferAttestation) /\ WF_vars(GrantB) /\ WF_vars(LaunchB)
AutomaticProgress ==
    (<>[](coordinator.up /\ (AutomaticEvidence \/ Method # "held"))) => <>BStarted
OperatorProgress ==
    (<>[](coordinator.up /\ (AcceptableConfirmation \/ Method # "held")))
        => <>BStarted
OfferProgress ==
    [](([]OfferEligible) => <>(coordinator.activeOffer # 0 \/ Method # "held"))

\* Negate reachability targets so TLC emits positive example traces.
NoOperatorOverlap ==
    ~(BStarted /\ execution.work = "descendants running" /\ ValidOperatorAudit(ledger.settlement.audit))

NoManualUnknownAfterRestart ==
    ~(BStarted /\ OperatorReleased /\ ledger.outcome = "unknown"
      /\ coordinator.recovery = "restored audit" /\ coordinator.rejected = "A while B holds grant")

NoOwnerFenceRelease ==
    ~(BStarted /\ Method = "owner receipt" /\ execution.starts = 0)

NoRebootRelease ==
    ~(BStarted /\ Method = "verified reboot" /\ execution.starts = 1 /\ ledger.outcome = "unknown")

NoKnownResultWhileHeld ==
    ~(Unresolved /\ execution.work = "descendants running" /\ ledger.outcome = "success")

NoWrongConfirmationRejected ==
    ~(Unresolved /\ ~execution.ownerAvailable /\ coordinator.rejected = "OldA")

NoRestoredContactRejectsPending ==
    ~(Unresolved /\ execution.ownerAvailable /\ coordinator.rejected = "A on restored contact")

NoConfirmationLostOnCrash ==
    ~(Unresolved /\ ~execution.ownerAvailable /\ coordinator.recovery = "dropped response")

NoStaleResponseThenFreshCommit ==
    ~(OperatorReleased /\ coordinator.rejected = "A for retired offer" /\ firstRelease.audit.response.offer = 2)

NoResponseDiscardedWhileFree ==
    ~(OperatorReleased /\ ledger.slot = "free" /\ coordinator.rejected = "A while slot is free")

NoLateOriginalResult ==
    ~(OperatorReleased /\ execution.lateOriginalResult /\ ledger.outcome = "success")

====
