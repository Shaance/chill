---- MODULE RecoverySleep ----
EXTENDS Naturals

CONSTANTS MaxSleeps, FreeOnWake
VARIABLES execution, coordinator, ledger, firstRelease, power, sleeps, witness

Base == INSTANCE RecoveryContract WITH Mutation <- "Stable"

baseVars == <<execution, coordinator, ledger, firstRelease>>
vars == <<execution, coordinator, ledger, firstRelease, power, sleeps, witness>>

Init == Base!Init /\ power = "awake" /\ sleeps = 0 /\ witness = "none"

\* Proof history only. The witnessed order includes a new contact observation
\* after wake and evidence that did not come from the wake itself.
AfterAwakeStep ==
    CASE witness = "woke with A held" /\ Base!LoseOwnerContact
            -> "contact lost after wake"
      [] witness = "contact lost after wake" /\ Base!RestoreOwnerContact
            -> "same owner rejoined"
      [] witness = "same owner rejoined" /\ Base!SaveOwnerReceipt
            -> "receipt after rejoin"
      [] OTHER -> witness

WhileAwake(action) ==
    /\ power = "awake"
    /\ action
    /\ witness' = AfterAwakeStep
    /\ UNCHANGED <<power, sleeps>>

\* The full base check owns operator confirmations and unrelated transport
\* inputs. This wrapper explores the automatic path with and without reboot.
LaunchA == WhileAwake(Base!LaunchA)
LeaderExits == WhileAwake(Base!LeaderExits)
CloseWork == WhileAwake(Base!CloseWork)
RecordOriginalResult == WhileAwake(Base!RecordOriginalResult)
SaveOwnerReceipt == WhileAwake(Base!SaveOwnerReceipt)
LoseOwnerContact == WhileAwake(Base!LoseOwnerContact)
RestoreOwnerContact == WhileAwake(Base!RestoreOwnerContact)
CrashCoordinator == WhileAwake(Base!CrashCoordinator)
RestartCoordinator == WhileAwake(Base!RestartCoordinator)
RebootLocalHost == WhileAwake(Base!RebootLocalHost)
InspectBoot == WhileAwake(Base!InspectBoot)
ReleaseAutomatically == WhileAwake(Base!ReleaseAutomatically)
GrantB == WhileAwake(Base!GrantB)
LaunchB == WhileAwake(Base!LaunchB)

Suspend ==
    /\ power = "awake" /\ sleeps < MaxSleeps
    /\ power' = "asleep" /\ sleeps' = sleeps + 1
    /\ witness' = IF witness = "none" /\ execution.boot = "old"
                      /\ execution.work = "leader running" /\ execution.ownerAvailable
                      /\ Base!Unresolved /\ ledger.b = "waiting"
                   THEN "suspended with A held" ELSE witness
    /\ UNCHANGED baseVars

FullWake ==
    /\ power = "asleep" /\ power' = "awake"
    /\ witness' = IF witness = "suspended with A held"
                   THEN "woke with A held" ELSE witness
    /\ ledger' = IF FreeOnWake /\ Base!Unresolved
                  THEN [ledger EXCEPT !.slot = "free"] ELSE ledger
    /\ UNCHANGED <<execution, coordinator, firstRelease, sleeps>>

RebootDuringSuspend ==
    /\ power = "asleep" /\ power' = "awake"
    /\ Base!RebootLocalHost
    /\ witness' = IF witness = "suspended with A held"
                   THEN "reboot while suspended with A held" ELSE witness
    /\ UNCHANGED sleeps

Next ==
    \/ LaunchA \/ LeaderExits \/ CloseWork \/ RecordOriginalResult \/ SaveOwnerReceipt
    \/ LoseOwnerContact \/ RestoreOwnerContact \/ CrashCoordinator \/ RestartCoordinator
    \/ RebootLocalHost \/ InspectBoot \/ ReleaseAutomatically \/ GrantB \/ LaunchB
    \/ Suspend \/ FullWake \/ RebootDuringSuspend
Spec == Init /\ [][Next]_vars

RefinesRecovery == Base!Init /\ [][Base!Next]_baseVars
RecoverySafety ==
    /\ Base!AutomaticReleaseIsProven /\ Base!OperatorReleaseMatchesConfirmation
    /\ Base!ReleaseProvenanceIsImmutable /\ Base!OverlapHasOperatorAudit
    /\ Base!BRetainsGrant /\ Base!ResultIsAuthentic /\ Base!OneLaunch
WakeCannotCauseOverlap == Base!OverlapHasOperatorAudit
NoSuccessorWithoutObservation == ledger.b # "waiting" => Base!Method # "held"
NoSameBootRejoinReceipt ==
    ~(witness = "receipt after rejoin" /\ execution.boot = "old"
      /\ Base!Method = "owner receipt" /\ Base!BStarted)
NoVerifiedRebootDuringSuspend ==
    ~(witness = "reboot while suspended with A held" /\ Base!Method = "verified reboot"
      /\ execution.starts = 1 /\ ledger.outcome = "unknown" /\ Base!BStarted)

FairSpec == Spec /\ WF_vars(ReleaseAutomatically) /\ WF_vars(GrantB) /\ WF_vars(LaunchB)
AwakeProgress ==
    (<>[](power = "awake" /\ coordinator.up
          /\ (Base!AutomaticEvidence \/ Base!Method # "held"))) => <>Base!BStarted

====
