---- MODULE QueueReservationsFirstGrant ----
EXTENDS QueueReservations

FirstSlotEligible ==
    IF Fault = "RequireNormal" THEN sample = "Healthy"
    ELSE sample # "Critical" \/ Fault = "BypassCritical"
FirstSlotGate == (NewGrant /\ reserved = {}) => FirstSlotEligible
CriticalBlocksFirstGrant == [][(NewGrant /\ reserved = {}) => sample # "Critical"]_vars
NewGrantRequiresQueued == [][\A j \in reserved' \ reserved: phase[j] = "Queued"]_vars

ObserveCritical ==
    /\ sample' = "Critical" /\ cooldown' = CoolingSamples
    /\ UNCHANGED <<phase, execution, evidence, reserved, held, up, class>>
PressureSafetyNext == (Next /\ FirstSlotGate) \/ ObserveCritical
PressureSafetySpec == Init /\ [][PressureSafetyNext]_vars

\* Disk and caller eligibility stay true. At C=1 the Warning suffix has one
\* non-stuttering transition at a time, with bounded terminating owner work.
PressureInit ==
    /\ phase = [j \in Jobs |-> "Queued"]
    /\ execution = [j \in Jobs |-> "Unspawned"]
    /\ evidence = {} /\ reserved = {} /\ held = {}
    /\ up = TRUE /\ class = [j \in Jobs |-> "Known"]
    /\ sample = "Critical" /\ cooldown = CoolingSamples
PressureGrant(j) == DurablyGrant(j) /\ FirstSlotGate
PressureNext ==
    IF sample = "Critical" THEN ObserveWarning \/ (\E j \in Jobs: PressureGrant(j))
    ELSE \E j \in Jobs:
        PressureGrant(j) \/ Spawn(j) \/ ProcessExit(j) \/ OwnerProvidesEvidence(j) \/ Reconcile(j)
PressureSpec == PressureInit /\ [][PressureNext]_vars /\ WF_vars(PressureNext)
WarningDrainsFIFO ==
    (<>[](sample = "Warning")) => <>(\A j \in Jobs: phase[j] = "Resolved")
NeverThirdGrantAtWarning == ~(sample = "Warning" /\ phase[3] = "Granted")
====
