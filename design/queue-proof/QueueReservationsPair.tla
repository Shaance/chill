---- MODULE QueueReservationsPair ----
EXTENDS QueueReservations

CONSTANTS JobClass, CaseSet, Mode, Mutant
VARIABLES scenario, enrolled, qualification, host, epoch, builds, live

ClassKeys == {"herder-key", "hn-key", "other-key"}
ExampleClasses == <<"herder-key", "hn-key", "other-key">>
Pair(i,j) == {JobClass[i], JobClass[j]}
Pair12 == Pair(1,2)
Pair23 == Pair(2,3)
AllCases == {"G1","G2","G3","G4","G5","G6","G7","G8","G9","G10","G+"}
PositiveCase == {"G+"}
EvidenceVars == <<enrolled, qualification, host, epoch, builds, live>>
PairVars == <<scenario, enrolled, qualification, host, epoch, builds, live>>
VarsP == <<vars, PairVars>>

RecordFor(key,h,e,b) == [present |-> TRUE, pair |-> key, host |-> h, epoch |-> e,
                          builds |-> b, expired |-> FALSE, envelope |-> "Inside"]
NoRecord == [RecordFor({}, "h1", "e1", "b1") EXCEPT !.present = FALSE]
PairTypeOK ==
    /\ JobClass \in [Jobs -> ClassKeys]
    /\ scenario \in CaseSet /\ enrolled \subseteq SUBSET ClassKeys
    /\ host \in {"h1","h2"} /\ epoch \in {"e1","e2"} /\ builds \in {"b1","b2"}
    /\ live \in {"Inside","Outside","Unknown"}
    /\ qualification \in [present: BOOLEAN, pair: SUBSET ClassKeys, host: {"h1","h2"},
                         epoch: {"e1","e2"}, builds: {"b1","b2"}, expired: BOOLEAN,
                         envelope: {"Inside"}]

SeedRecord == RecordFor(Pair12, "h1", "e1", "b1")
RecordInput == CASE scenario = "G1" -> NoRecord
                [] scenario = "G2" -> [SeedRecord EXCEPT !.pair = Pair(1,3)]
                [] scenario = "G3" -> [SeedRecord EXCEPT !.host = "h2"]
                [] scenario = "G4" -> [SeedRecord EXCEPT !.epoch = "e2"]
                [] scenario = "G5" -> [SeedRecord EXCEPT !.expired = TRUE]
                [] scenario = "G6" -> [SeedRecord EXCEPT !.builds = "b2"]
                [] OTHER -> SeedRecord

Expected == [k \in AllCases |-> CASE k = "G1" -> "noRecord"
                                     [] k = "G2" -> "wrongPair"
                                     [] k = "G3" -> "wrongHost"
                                     [] k = "G4" -> "staleEpoch"
                                     [] k = "G5" -> "expired"
                                     [] k = "G6" -> "buildChanged"
                                     [] k = "G7" -> "liveUnknown"
                                     [] k = "G8" -> "outsideEnvelope"
                                     [] k = "G9" -> "notEnrolled"
                                     [] k = "G10" -> "paging"
                                     [] OTHER -> "ok"]

\* State 4 of the exact base's recorded can-overlap trace; for G10 apply
\* one base ObserveWarning to the seed. See pair-qualification.md.
InitSeed ==
    /\ scenario \in CaseSet
    /\ phase = <<"Granted","Queued","Queued">>
    /\ execution = <<"Running","Unspawned","Unspawned">>
    /\ class = <<"Known","Known","Known">>
    /\ reserved = {1} /\ held = {} /\ evidence = {} /\ up = TRUE
    /\ sample = IF scenario = "G10" THEN "Warning" ELSE "Healthy"
    /\ cooldown = IF scenario = "G10" THEN CoolingSamples ELSE 0
    /\ enrolled = IF scenario = "G9" THEN {} ELSE {Pair12}
    /\ qualification = RecordInput
    /\ host = "h1" /\ epoch = "e1" /\ builds = "b1"
    /\ live = CASE scenario = "G7" -> "Unknown"
                [] scenario = "G8" -> "Outside"
                [] OTHER -> "Inside"

QualificationMatches(key, requireHost) ==
    IF ~qualification.present THEN FALSE
    ELSE /\ qualification.pair = key
         /\ (requireHost => qualification.host = host)
         /\ qualification.epoch = epoch
         /\ qualification.builds = builds
         /\ ~qualification.expired

LiveInEnvelope ==
    IF ~qualification.present THEN FALSE ELSE live = qualification.envelope

PairEligible(key) ==
    /\ FreshHeadroom /\ key \in enrolled
    /\ QualificationMatches(key, TRUE) /\ LiveInEnvelope

Reason(key) ==
    IF ~FreshHeadroom THEN "paging"
    ELSE IF key \notin enrolled THEN "notEnrolled"
    ELSE IF ~qualification.present THEN "noRecord"
    ELSE IF qualification.pair # key THEN "wrongPair"
    ELSE IF qualification.host # host THEN "wrongHost"
    ELSE IF qualification.epoch # epoch THEN "staleEpoch"
    ELSE IF qualification.builds # builds THEN "buildChanged"
    ELSE IF qualification.expired THEN "expired"
    ELSE IF live = "Unknown" THEN "liveUnknown"
    ELSE IF ~LiveInEnvelope THEN "outsideEnvelope"
    ELSE "ok"

GrantCheck(key) ==
    /\ FreshHeadroom /\ key \in enrolled
    /\ QualificationMatches(key, Mutant # "noHost")
    /\ (LiveInEnvelope \/ (Mutant = "unknownInside" /\ live = "Unknown"))

GrantP(j) ==
    /\ DurablyGrant(j)
    /\ (reserved = {} \/ Mutant = "base" \/
        (Mutant # "serialOnly" /\ \A i \in reserved: GrantCheck(Pair(i,j))))
    /\ UNCHANGED PairVars

OtherBase ==
    \/ \E j \in Jobs:
        \/ Spawn(j) \/ ProcessExit(j) \/ FenceUnspawned(j)
        \/ OwnerProvidesEvidence(j) \/ Reconcile(j) \/ LoseContact(j) \/ RecoverContact(j)
    \/ CrashScheduler \/ RestartScheduler
    \/ ObserveHealthy \/ ObserveWarning \/ LoseFreshness

Deteriorate ==
    /\ qualification.present
    /\ LiveInEnvelope /\ qualification.builds = builds /\ ~qualification.expired
    /\ \/ /\ live' = "Outside" /\ UNCHANGED <<builds, qualification>>
       \/ /\ builds = "b1" /\ builds' = "b2" /\ UNCHANGED <<live, qualification>>
       \/ /\ qualification' = [qualification EXCEPT !.expired = TRUE]
          /\ UNCHANGED <<live, builds>>
    /\ UNCHANGED enrolled

\* Replacing the record cannot turn an outside reading into headroom.
QualifyNextPair ==
    /\ phase[1] = "Resolved" /\ reserved = {2} /\ phase[3] = "Queued"
    /\ qualification.present /\ qualification.pair = Pair12
    /\ qualification' = RecordFor(Pair23, host, epoch, builds)
    /\ enrolled' = enrolled \cup {Pair23}
    /\ live' = "Outside"
    /\ UNCHANGED builds

RecoverReading ==
    /\ qualification.present /\ live = "Outside"
    /\ QualificationMatches(qualification.pair, TRUE)
    /\ live' = qualification.envelope
    /\ UNCHANGED <<enrolled, qualification, builds>>

EnvP ==
    /\ Mode = "Dynamic"
    /\ (Deteriorate \/ QualifyNextPair \/ RecoverReading)
    /\ reserved' = IF Mutant = "revokeOnEnv" /\ reserved = {1,2}
                    THEN reserved \ {1} ELSE reserved
    /\ UNCHANGED <<scenario, host, epoch, phase, execution, evidence, held, up, class, sample, cooldown>>

GrantHeadP == \E j \in Jobs: GrantP(j)
NextP ==
    /\ (GrantHeadP \/ (OtherBase /\ UNCHANGED PairVars) \/ EnvP)
    \* Keep the unhealthy evidence fixed in the negative static fixture.
    /\ (scenario = "G10" => sample' # "Healthy")

SpecP == InitSeed /\ [][NextP]_VarsP
ReconcileP(j) == Reconcile(j) /\ UNCHANGED PairVars
UsableSpawnP(j) == UsableSpawn(j) /\ UNCHANGED PairVars
FairSpecP == SpecP /\ WF_VarsP(GrantHeadP)
                   /\ \A j \in Jobs: WF_VarsP(ReconcileP(j)) /\ WF_VarsP(UsableSpawnP(j))

SecondGrantExact ==
    [][\A j \in reserved' \ reserved:
        reserved # {} => \A i \in reserved: PairEligible(Pair(i,j))]_VarsP

InitialPairHead == reserved = {1} /\ phase[2] = "Queued"
ReasonMatches ==
    (InitialPairHead /\ (FreshHeadroom <=> (scenario # "G10"))) =>
        Reason(Pair12) = Expected[scenario]

ProjectsToBase == [][Next \/ UNCHANGED vars]_VarsP
NoOverlapUnlessExact == scenario # "G+" => Cardinality(reserved) <= 1
NoRevokeOnEvidence == [][EvidenceVars' # EvidenceVars => reserved' = reserved]_VarsP

OutsideForNext ==
    /\ reserved = {2} /\ phase[3] = "Queued" /\ Pair23 \in enrolled
    /\ FreshHeadroom /\ QualificationMatches(Pair23,TRUE) /\ live = "Outside"

ThirdWaitsOutside == [][OutsideForNext => 3 \notin reserved']_VarsP
OverlapOpportunity ==
    /\ up /\ held = {} /\ InitialPairHead
    /\ execution[1] = "Running" /\ PairEligible(Pair12)
ProgressWithExactPair == (<>[]OverlapOpportunity) => <>(2 \in reserved)

SerialOpportunity == up /\ reserved = {} /\ phase[1] = "Resolved" /\ phase[2] = "Queued"
SerialAfterSettlement == (<>[]SerialOpportunity) => <>(2 \in reserved)

\* Intentional invariant violations are reachability witnesses.
NeverExactSecond == ~(scenario = "G+" /\ reserved = {1,2})
NeverBothWhileOutside == ~(reserved = {1,2} /\ live = "Outside")
NeverExactNextPairOutside == ~(OutsideForNext /\ execution[2] = "Running")
NeverNextPairRecovered == ~(reserved = {2,3} /\ execution[2] = "Running" /\ PairEligible(Pair23))
====
