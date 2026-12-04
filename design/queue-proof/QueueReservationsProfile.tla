---- MODULE QueueReservationsProfile ----
EXTENDS QueueReservations

CONSTANTS Profile, ClassesWithoutEstimate, Variant
VARIABLES profileInputs, activeCapacity, checkpoint

ProfileVars == <<vars, profileInputs, activeCapacity, checkpoint>>
SensorNames == {"memory", "paging", "cpu", "disk"}
OrdinaryClasses == {"cargo-build", "cargo-check"}
JobKeys == <<"cargo-build", "cargo-check", "cargo-build">>

TEST_BUDGET_MEMORY == IF Profile = "Interactive" THEN 6 ELSE 7
TEST_MARGIN_MEMORY == 1
TEST_BUDGET_PAGING == 1
TEST_BUDGET_MIN_CPU_IDLE == 1
TEST_BUDGET_DISK_FLOOR == 3
TEST_ESTIMATES == [key \in OrdinaryClasses |-> [memory |-> 3, scratch |-> 1]]

AllFresh == [r \in SensorNames |-> "Fresh"]
AllMissing == [r \in SensorNames |-> "Missing"]
Fitting == [freshness |-> AllFresh, paging |-> 0, cpuIdle |-> 2, diskFree |-> 5]
Unavailable == [Fitting EXCEPT !.freshness = AllMissing]
StaleReadings == {[Fitting EXCEPT !.freshness[r] = "Stale"] : r \in SensorNames}
MissingReadings == {[Fitting EXCEPT !.freshness[r] = "Missing"] : r \in SensorNames}
ScratchShort == [Fitting EXCEPT !.diskFree = TEST_BUDGET_DISK_FLOOR + 1]
LowCpu == [Fitting EXCEPT !.cpuIdle = 0]
HighPaging == [Fitting EXCEPT !.paging = TEST_BUDGET_PAGING + 1]
Readings == StaleReadings \cup MissingReadings \cup
    {Fitting, Unavailable, ScratchShort, LowCpu, HighPaging,
     [Fitting EXCEPT !.diskFree = TEST_BUDGET_DISK_FLOOR - 1]}

InitialProfileState ==
    /\ Init
    /\ class = [j \in Jobs |-> "Known"]
    /\ profileInputs = Unavailable
    /\ activeCapacity = 2

InitProfile == InitialProfileState /\ checkpoint = "Off"
InitTimeline == InitialProfileState /\ checkpoint = "AwaitAB"

KnownEstimate(j) ==
    JobKeys[j] \in ((DOMAIN TEST_ESTIMATES) \ ClassesWithoutEstimate)

BudgetGate(i,j, variant) ==
    LET a == TEST_ESTIMATES[JobKeys[i]]
        b == TEST_ESTIMATES[JobKeys[j]]
        scratch == IF variant = "noScratch" THEN 0 ELSE a.scratch + b.scratch
    IN /\ a.memory + b.memory + TEST_MARGIN_MEMORY <= TEST_BUDGET_MEMORY
       /\ profileInputs.diskFree >= TEST_BUDGET_DISK_FLOOR + scratch
       /\ (variant = "noPaging" \/ profileInputs.paging <= TEST_BUDGET_PAGING)
       /\ (variant = "noCpu" \/ profileInputs.cpuIdle >= TEST_BUDGET_MIN_CPU_IDLE)

FitsBudgets(i,j) == BudgetGate(i,j,"None")

FreshForOverlap == \A r \in SensorNames: profileInputs.freshness[r] = "Fresh"
AgeAllowed ==
    \A r \in SensorNames:
        \/ profileInputs.freshness[r] = "Fresh"
        \/ /\ Variant = "stale" /\ profileInputs.freshness[r] = "Stale"
        \/ /\ Variant = "missing" /\ profileInputs.freshness[r] = "Missing"

OpenProfileSlot == activeCapacity = 2 /\ Cardinality(reserved) = 1
OverlapFrame == OpenProfileSlot /\ FreshHeadroom
OverlapEligible(j) ==
    /\ OverlapFrame /\ FreshForOverlap /\ KnownEstimate(j)
    /\ \A i \in reserved: KnownEstimate(i) /\ FitsBudgets(i,j)

\* This mutation supplies healthy values only to the base admission decision.
\* The modeled observations remain warning, and the normal grant is unchanged.
LOCAL IgnoringPressure == INSTANCE QueueReservations WITH sample <- "Healthy", cooldown <- 0
PressureBypass == Variant = "noPressure" /\ sample = "Warning"

ProfileGrant(j) ==
    /\ \/ DurablyGrant(j)
       \/ /\ PressureBypass /\ IgnoringPressure!DurablyGrant(j)
          /\ UNCHANGED <<sample, cooldown>>
    /\ \/ reserved = {}
       \/ /\ OpenProfileSlot /\ (FreshHeadroom \/ PressureBypass) /\ AgeAllowed
          /\ (KnownEstimate(j) \/ Variant = "noEstimate")
          /\ \A i \in reserved:
               /\ (KnownEstimate(i) \/ Variant = "noIncumbent")
               /\ BudgetGate(i,j,Variant)
       \/ /\ Variant = "third" /\ activeCapacity = 1 /\ Cardinality(reserved) = 2
          /\ \A i \in reserved: execution[i] = "Running"
    /\ UNCHANGED <<profileInputs, activeCapacity>>

ObserveProfile ==
    /\ up /\ profileInputs' \in Readings
    /\ UNCHANGED <<vars, activeCapacity>>

RestartAtC1 ==
    /\ RestartScheduler
    /\ activeCapacity' = 1 /\ profileInputs' = Unavailable

RevokeOnPressureMutant ==
    /\ Variant = "revoke" /\ Cardinality(reserved) = 2 /\ sample = "Healthy"
    /\ \A j \in reserved: execution[j] = "Running"
    /\ sample' = "Warning" /\ cooldown' = CoolingSamples
    /\ reserved' = reserved \ {CHOOSE i \in reserved: TRUE}
    /\ UNCHANGED <<phase, execution, evidence, held, up, class, profileInputs, activeCapacity>>

PolicyNext ==
    \/ \E j \in Jobs: ProfileGrant(j)
    \/ /\ Next /\ ~NewGrant /\ ~(~up /\ up')
       /\ UNCHANGED <<profileInputs, activeCapacity>>
    \/ RestartAtC1
    \/ ObserveProfile
    \/ RevokeOnPressureMutant

NextProfile == PolicyNext /\ UNCHANGED checkpoint
SpecProfile == InitProfile /\ [][NextProfile]_ProfileVars

ProfileTypeOK == TypeOK /\ profileInputs \in Readings /\ activeCapacity \in {1, 2}
NoThird == Cardinality(reserved) <= 2
SecondGrantRequiresInputs ==
    [][reserved # {} => \A j \in reserved' \ reserved: OverlapEligible(j)]_ProfileVars
PressurePreservesReservations ==
    [][(sample' = "Warning" /\ UNCHANGED <<phase, execution, evidence, held, up, class>>)
        => reserved' = reserved]_ProfileVars
RestartPreservesReservations ==
    [][(~up /\ up') => (reserved' = reserved /\ activeCapacity' = 1
                         /\ profileInputs' = Unavailable)]_ProfileVars
RecoveryWaitsForDrain ==
    [][(up /\ activeCapacity = 1 /\ reserved # {}) => ~NewGrant]_ProfileVars
ProjectsToBaseProfile == [][Next \/ UNCHANGED vars]_ProfileVars

BothOrdinaryHeld ==
    /\ up /\ reserved = {1,2}
    /\ execution[1] = "Running" /\ execution[2] = "Running"
    /\ JobKeys[1] # JobKeys[2]

\* This is capacity that could really grant absent the independent profile fact.
OneRunningWithFreeSlot ==
    /\ up /\ reserved = {1} /\ held = {}
    /\ execution[1] = "Running" /\ phase[2] = "Queued" /\ OverlapFrame

ExactASettledAndBRunning ==
    /\ up /\ reserved = {2} /\ held = {}
    /\ phase[1] = "Resolved" /\ execution[1] = "Exited" /\ 1 \in evidence
    /\ execution[2] = "Running" /\ phase[3] = "Queued"

\* Restrict the witness order without supplying a grant or an owner transition.
\* Denied slots still admit a real grant action if a mutant permits it.
TimelineNext ==
    /\ PolicyNext
    /\ CASE checkpoint = "AwaitAB" ->
            /\ up /\ up' /\ sample' # "Warning"
            /\ (NewGrant /\ reserved # {} => FreshForOverlap)
            /\ checkpoint' = IF BothOrdinaryHeld' THEN "RunningAB" ELSE "AwaitAB"
         [] checkpoint = "RunningAB" ->
            \/ /\ (ObserveWarning \/ RevokeOnPressureMutant) /\ checkpoint' = "PressuredAB"
            \/ /\ CrashScheduler /\ checkpoint' = "BeforeC1Restart"
         [] checkpoint = "BeforeC1Restart" ->
            /\ RestartAtC1 /\ checkpoint' = "RecoveredAB"
         [] checkpoint = "RecoveredAB" ->
            \/ /\ ObserveHealthy /\ checkpoint' = "RecoveredAB"
            \/ /\ ObserveProfile /\ profileInputs' = Fitting /\ checkpoint' = "RecoveredAB"
            \/ /\ ProfileGrant(3) /\ checkpoint' = "BadGrant"
            \/ /\ ProcessExit(1) /\ checkpoint' = "AExited"
         [] checkpoint = "PressuredAB" ->
            /\ ProcessExit(1) /\ checkpoint' = "AExited"
         [] checkpoint = "AExited" ->
            /\ OwnerProvidesEvidence(1) /\ checkpoint' = "AReceipt"
         [] checkpoint = "AReceipt" ->
            /\ Reconcile(1) /\ checkpoint' = "FreedSlot"
         [] checkpoint = "FreedSlot" ->
            IF activeCapacity = 2 /\ sample = "Warning"
            THEN /\ ObserveProfile /\ profileInputs' = Fitting /\ checkpoint' = "PressureSlot"
            ELSE IF FreshHeadroom
                 THEN /\ ObserveProfile
                      /\ IF activeCapacity = 1
                         THEN /\ profileInputs' = Fitting /\ checkpoint' = "C1FreshSlot"
                         ELSE /\ profileInputs' \in StaleReadings /\ checkpoint' = "StaleSlot"
                 ELSE /\ ObserveHealthy /\ checkpoint' = "FreedSlot"
         [] checkpoint = "PressureSlot" ->
            \/ /\ ProfileGrant(3) /\ checkpoint' = "BadGrant"
            \/ /\ ObserveHealthy /\ checkpoint' = "FreedSlot"
         [] checkpoint = "StaleSlot" ->
            \/ /\ ProfileGrant(3) /\ checkpoint' = "BadGrant"
            \/ /\ ObserveProfile /\ profileInputs' \in MissingReadings
               /\ checkpoint' = "MissingSlot"
         [] checkpoint = "MissingSlot" ->
            \/ /\ ProfileGrant(3) /\ checkpoint' = "BadGrant"
            \/ /\ ObserveProfile /\ profileInputs' = Fitting
               /\ checkpoint' = "FreshSlot"
         [] checkpoint = "C1FreshSlot" ->
            /\ ProfileGrant(3) /\ checkpoint' = "BadGrant"
         [] checkpoint = "FreshSlot" ->
            /\ ProfileGrant(3) /\ checkpoint' = "GrantedC"
         [] checkpoint = "GrantedC" ->
            /\ Spawn(3) /\ checkpoint' = "RunningBC"
         [] OTHER -> FALSE

SpecTimeline == InitTimeline /\ [][TimelineNext]_ProfileVars
NoBadTimelineGrant == checkpoint # "BadGrant"

NoGrantOnIsolatedBudgetFailure ==
    [][(OneRunningWithFreeSlot /\ profileInputs \in {ScratchShort, LowCpu, HighPaging})
        => ~NewGrant]_ProfileVars
NoGrantWithoutConfiguredEstimate ==
    [][(OneRunningWithFreeSlot /\ profileInputs = Fitting
        /\ (~KnownEstimate(1) \/ ~KnownEstimate(2))) => ~NewGrant]_ProfileVars

\* Intentional invariant violations are reachability witnesses.
NeverBothOrdinary == ~BothOrdinaryHeld
NeverElevatedWithFreeSlot ==
    ~(checkpoint = "PressureSlot" /\ OpenProfileSlot /\ ExactASettledAndBRunning
      /\ sample = "Warning" /\ profileInputs = Fitting
      /\ KnownEstimate(2) /\ KnownEstimate(3) /\ FitsBudgets(2,3))
NeverStaleWithFreeSlot ==
    ~(checkpoint = "StaleSlot" /\ activeCapacity = 2
      /\ ExactASettledAndBRunning /\ FreshHeadroom /\ profileInputs \in StaleReadings)
NeverMissingWithFreeSlot ==
    ~(checkpoint = "MissingSlot" /\ activeCapacity = 2
      /\ ExactASettledAndBRunning /\ FreshHeadroom /\ profileInputs \in MissingReadings)
NeverBothUnderPressure ==
    ~(checkpoint = "PressuredAB" /\ BothOrdinaryHeld /\ sample = "Warning")
NeverBothAfterC1Restart ==
    ~(checkpoint = "RecoveredAB" /\ BothOrdinaryHeld /\ activeCapacity = 1)
NeverFreshC1AfterA ==
    ~(checkpoint = "C1FreshSlot" /\ activeCapacity = 1
      /\ ExactASettledAndBRunning /\ FreshHeadroom /\ profileInputs = Fitting)
NeverNextAfterPressure ==
    ~(checkpoint = "RunningBC" /\ reserved = {2,3} /\ execution[2] = "Running"
      /\ execution[3] = "Running" /\ execution[1] = "Exited" /\ 1 \in evidence)
====
