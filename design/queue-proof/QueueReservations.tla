---- MODULE QueueReservations ----
EXTENDS Naturals, FiniteSets
CONSTANTS C, Fault

Jobs == 1..3
Classes == {"Known", "Unfamiliar"}
Samples == {"Healthy", "Warning", "Stale", "Missing"}
CoolingSamples == 2

VARIABLES phase, execution, evidence, reserved, held, up, class, sample, cooldown
vars == <<phase, execution, evidence, reserved, held, up, class, sample, cooldown>>

Init == /\ phase = [j \in Jobs |-> "Queued"]
        /\ execution = [j \in Jobs |-> "Unspawned"]
        /\ evidence = {} /\ reserved = {} /\ held = {}
        /\ up = TRUE /\ class \in [Jobs -> Classes]
        /\ sample = "Missing" /\ cooldown = 0

Weight(j) == IF class[j] = "Unfamiliar" THEN C ELSE 1
Demand(js) == Cardinality(js) + (C - 1) * Cardinality({j \in js: class[j] = "Unfamiliar"})
BookDemand(js) == IF Fault = "SmallUnfamiliar" THEN Cardinality(js) ELSE Demand(js)
FreshHeadroom == sample = "Healthy" /\ cooldown = 0
AdmissionBudget ==
    IF \/ FreshHeadroom
       \/ Fault = "StaleHealthy" /\ sample = "Stale" /\ cooldown = 0
       \/ Fault = "MissingHealthy" /\ sample = "Missing" /\ cooldown = 0
       \/ Fault = "SkipCooldown" /\ sample = "Healthy"
    THEN (IF Fault = "SerialOnly" THEN 1 ELSE C) ELSE 1

IsHead(j) == \A k \in 1..(j - 1): phase[k] # "Queued"

\* At empty occupancy the fallback permits one job, reserving its full stated
\* weight even when it is unfamiliar. Additional admission needs headroom.
DurablyGrant(j) ==
    /\ up /\ phase[j] = "Queued"
    /\ (IsHead(j) \/ Fault = "SkipHead")
    /\ (reserved \cap held = {} \/ Fault = "IgnoreHeld")
    /\ IF reserved = {} THEN BookDemand({j}) <= C
       ELSE BookDemand(reserved \cup {j}) <= AdmissionBudget
    /\ phase' = [phase EXCEPT ![j] = "Granted"]
    /\ reserved' = reserved \cup {j}
    /\ UNCHANGED <<execution, evidence, held, up, class, sample, cooldown>>

\* Like QueueRecovery, an issued grant can reach the OS after the actor fails.
Spawn(j) == /\ phase[j] = "Granted" /\ execution[j] = "Unspawned"
            /\ execution' = [execution EXCEPT ![j] = "Running"]
            /\ UNCHANGED <<phase, evidence, reserved, held, up, class, sample, cooldown>>

ProcessExit(j) == /\ execution[j] = "Running"
                  /\ execution' = [execution EXCEPT ![j] = "Exited"]
                  /\ IF Fault = "ReleaseOnExit"
                     THEN /\ phase' = [phase EXCEPT ![j] = "Resolved"]
                          /\ reserved' = reserved \ {j} /\ held' = held \ {j}
                     ELSE UNCHANGED <<phase, reserved, held>>
                  /\ UNCHANGED <<evidence, up, class, sample, cooldown>>

FenceUnspawned(j) == /\ phase[j] = "Granted" /\ execution[j] = "Unspawned"
                     /\ execution' = [execution EXCEPT ![j] = "Fenced"]
                     /\ UNCHANGED <<phase, evidence, reserved, held, up, class, sample, cooldown>>

OwnerProvidesEvidence(j) ==
    /\ phase[j] = "Granted" /\ execution[j] \in {"Exited", "Fenced"} /\ j \notin evidence
    /\ evidence' = evidence \cup {j}
    /\ UNCHANGED <<phase, execution, reserved, held, up, class, sample, cooldown>>

Reconcile(j) ==
    /\ up /\ phase[j] = "Granted" /\ j \in evidence /\ Fault # "NeverReconcile"
    /\ phase' = [phase EXCEPT ![j] = "Resolved"]
    /\ reserved' = reserved \ {j} /\ held' = held \ {j}
    /\ UNCHANGED <<execution, evidence, up, class, sample, cooldown>>

LoseContact(j) ==
    /\ phase[j] = "Granted" /\ j \notin held
    /\ held' = held \cup {j}
    /\ reserved' = IF Fault = "DropHeld" THEN reserved \ {j} ELSE reserved
    /\ UNCHANGED <<phase, execution, evidence, up, class, sample, cooldown>>

RecoverContact(j) ==
    /\ j \in held /\ held' = held \ {j}
    /\ UNCHANGED <<phase, execution, evidence, reserved, up, class, sample, cooldown>>

CrashScheduler ==
    /\ up /\ up' = FALSE
    /\ UNCHANGED <<phase, execution, evidence, reserved, held, class, sample, cooldown>>

RestartScheduler ==
    /\ ~up /\ up' = TRUE
    /\ sample' = "Missing" /\ cooldown' = CoolingSamples
    /\ UNCHANGED <<phase, execution, evidence, reserved, held, class>>

ObserveHealthy == /\ sample' = "Healthy"
                  /\ cooldown' = IF cooldown > 0 THEN cooldown - 1 ELSE 0
                  /\ UNCHANGED <<phase, execution, evidence, reserved, held, up, class>>

ObserveWarning == /\ sample' = "Warning" /\ cooldown' = CoolingSamples
                  /\ UNCHANGED <<phase, execution, evidence, reserved, held, up, class>>

LoseFreshness == /\ sample' \in {"Stale", "Missing"}
                 /\ cooldown' = IF Fault = "CoolOnStale" /\ sample' = "Stale" /\ cooldown > 0
                                THEN cooldown - 1 ELSE cooldown
                 /\ UNCHANGED <<phase, execution, evidence, reserved, held, up, class>>

Next == \/ \E j \in Jobs:
              \/ DurablyGrant(j) \/ Spawn(j) \/ ProcessExit(j)
              \/ FenceUnspawned(j) \/ OwnerProvidesEvidence(j) \/ Reconcile(j)
              \/ LoseContact(j) \/ RecoverContact(j)
        \/ CrashScheduler \/ RestartScheduler
        \/ ObserveHealthy \/ ObserveWarning \/ LoseFreshness

Spec == Init /\ [][Next]_vars
GrantHead == \E j \in Jobs: DurablyGrant(j)
UsableSpawn(j) == j \notin held /\ Spawn(j)
FairSpec == Spec /\ WF_vars(GrantHead)
            /\ \A j \in Jobs: WF_vars(Reconcile(j)) /\ WF_vars(UsableSpawn(j))

TypeOK == /\ phase \in [Jobs -> {"Queued", "Granted", "Resolved"}]
          /\ execution \in [Jobs -> {"Unspawned", "Running", "Exited", "Fenced"}]
          /\ evidence \subseteq Jobs /\ reserved \subseteq Jobs /\ held \subseteq Jobs
          /\ up \in BOOLEAN /\ class \in [Jobs -> Classes]
          /\ sample \in Samples /\ cooldown \in 0..CoolingSamples
ReservationsRepresentUnresolved == reserved = {j \in Jobs: phase[j] = "Granted"}
WithinPhysicalCapacity == Demand(reserved) <= C
RunningCovered == {j \in Jobs: execution[j] = "Running"} \subseteq reserved
HeldIsUnresolved == held \subseteq {j \in Jobs: phase[j] = "Granted"}
UnfamiliarExclusive == \A j \in reserved: class[j] = "Unfamiliar" => reserved = {j}
FIFO == \A j \in Jobs: phase[j] # "Queued" => IsHead(j)

NewGrant == reserved' \ reserved # {}
OverlapNeedsFreshHeadroom == [][(NewGrant /\ reserved # {}) => FreshHeadroom]_vars
HeldBlocksGrant == [][NewGrant => reserved \cap held = {}]_vars
RestartRequiresFreshSamples ==
    [][(~up /\ up') => (sample' = "Missing" /\ cooldown' = CoolingSamples)]_vars

ReleaseGate == \A j \in reserved \ reserved':
    phase[j] = "Granted" /\ phase'[j] = "Resolved" /\ j \in evidence
ReleaseNeedsEvidence == [][ReleaseGate]_vars

CooldownGate ==
    /\ (cooldown' < cooldown) =>
        (sample' = "Healthy" /\ cooldown' = cooldown - 1 /\ reserved' = reserved)
    /\ (sample' = "Warning") => cooldown' = CoolingSamples
CooldownOnlyFreshSamples == [][CooldownGate]_vars

HasStarted(j) == execution[j] \in {"Running", "Exited"}
Usable(j) == [](execution[j] # "Fenced") /\ <>[](j \notin held)
EarlierEvidence(j) == \A k \in 1..(j - 1): <>(k \in evidence)
ProgressAfterPredecessors == \A j \in Jobs:
    ((<>[]up) /\ EarlierEvidence(j) /\ Usable(j)) => <>HasStarted(j)
StableRoomForSecond ==
    /\ up /\ FreshHeadroom /\ 1 \in reserved /\ reserved \subseteq {1, 2}
    /\ execution[1] = "Running" /\ 1 \notin held
    /\ class[1] = "Known" /\ class[2] = "Known"
ProgressWithRoom == (C = 2 /\ <>[]StableRoomForSecond /\ Usable(2)) => <>HasStarted(2)

\* Deliberately false in suitable configurations. A failing check is a witness.
NeverOverlap == Cardinality({j \in Jobs: execution[j] = "Running"}) < 2
HeldRoomForSecond ==
    /\ up /\ FreshHeadroom /\ 1 \in reserved /\ reserved \subseteq {1, 2}
    /\ execution[1] = "Running" /\ 1 \in held
    /\ class[1] = "Known" /\ class[2] = "Known"
ProgressDespiteHeld ==
    (([]up) /\ <>[]HeldRoomForSecond /\ Usable(2)) => <>HasStarted(2)
NoHeadroomWithRunningFirst ==
    /\ up /\ reserved = {1} /\ execution[1] = "Running" /\ held = {}
    /\ ~FreshHeadroom /\ class[1] = "Known" /\ class[2] = "Known"
ProgressDespiteNoHeadroom ==
    (([]up) /\ <>[]NoHeadroomWithRunningFirst /\ Usable(2)) => <>HasStarted(2)

\* A direct temporal check against the unchanged legacy two-request module.
\* It forgets job 3, observations, contact and individual B settlement.
\* The legacy B has no fence path and spawns with the scheduler up.
LegacyBCompatible == /\ execution'[2] # "Fenced"
                     /\ (execution[2] = "Unspawned" /\ execution'[2] = "Running") => up
SingleSlotSpec == Init /\ [][Next /\ LegacyBCompatible]_vars
Legacy == INSTANCE QueueRecovery WITH
    FreeOnDisconnect <- FALSE, FreeOnRestart <- FALSE,
    slot <- IF phase[2] # "Queued" THEN "B" ELSE IF 1 \in reserved THEN "A" ELSE "Free",
    aStatus <- phase[1], aExecution <- execution[1], bExecution <- execution[2],
    aEvidence <- 1 \in evidence, schedulerUp <- up,
    aConnected <- TRUE, bEligible <- TRUE
RefinesSingleSlot == Legacy!Spec
====
