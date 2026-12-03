---- MODULE QueueRecovery ----
CONSTANTS FreeOnDisconnect, FreeOnRestart
VARIABLES slot, aStatus, aExecution, bExecution, aEvidence,
          schedulerUp, aConnected, bEligible
vars == <<slot, aStatus, aExecution, bExecution, aEvidence,
          schedulerUp, aConnected, bEligible>>

Init == /\ slot = "Free" /\ aStatus = "Queued"
        /\ aExecution = "Unspawned" /\ bExecution = "Unspawned"
        /\ aEvidence = FALSE /\ schedulerUp = TRUE
        /\ aConnected = TRUE /\ bEligible = TRUE

\* Both requests are waiting initially. This model gives A the first grant.
DurablyGrantA == /\ schedulerUp /\ slot = "Free" /\ aStatus = "Queued"
                 /\ slot' = "A" /\ aStatus' = "Granted"
                 /\ UNCHANGED <<aExecution, bExecution, aEvidence,
                                schedulerUp, aConnected, bEligible>>

DurablyGrantB == /\ schedulerUp /\ slot = "Free" /\ aStatus # "Queued"
                 /\ bEligible /\ slot' = "B"
                 /\ UNCHANGED <<aStatus, aExecution, bExecution, aEvidence,
                                schedulerUp, aConnected, bEligible>>

\* An already-issued grant can reach the OS even as the scheduler is failing.
\* The execution states describe actual work. Admission reads durable state.
SpawnA == /\ aStatus = "Granted" /\ aExecution = "Unspawned"
          /\ aExecution' = "Running"
          /\ UNCHANGED <<slot, aStatus, bExecution, aEvidence,
                         schedulerUp, aConnected, bEligible>>

SpawnB == /\ schedulerUp /\ slot = "B" /\ bExecution = "Unspawned"
          /\ bExecution' = "Running"
          /\ UNCHANGED <<slot, aStatus, aExecution, aEvidence,
                         schedulerUp, aConnected, bEligible>>

ProcessExitA == /\ aExecution = "Running" /\ aExecution' = "Exited"
                /\ UNCHANGED <<slot, aStatus, bExecution, aEvidence,
                               schedulerUp, aConnected, bEligible>>

ProcessExitB == /\ bExecution = "Running" /\ bExecution' = "Exited"
                /\ UNCHANGED <<slot, aStatus, aExecution, aEvidence,
                               schedulerUp, aConnected, bEligible>>

\* The owner can close the unspent launch path atomically with respect to SpawnA.
FenceUnspawnedA == /\ aStatus = "Granted" /\ aExecution = "Unspawned"
                   /\ aExecution' = "Fenced"
                   /\ UNCHANGED <<slot, aStatus, bExecution, aEvidence,
                                  schedulerUp, aConnected, bEligible>>

OwnerProvidesEvidenceA == /\ aExecution \in {"Exited", "Fenced"}
                          /\ ~aEvidence /\ aEvidence' = TRUE
                          /\ UNCHANGED <<slot, aStatus, aExecution, bExecution,
                                         schedulerUp, aConnected, bEligible>>

ReconcileA == /\ schedulerUp /\ aStatus = "Granted" /\ aEvidence
              /\ aStatus' = "Resolved"
              /\ slot' = IF slot = "A" THEN "Free" ELSE slot
              /\ UNCHANGED <<aExecution, bExecution, aEvidence,
                             schedulerUp, aConnected, bEligible>>

DisconnectA == /\ aConnected /\ aConnected' = FALSE
               /\ slot' = IF FreeOnDisconnect /\ slot = "A" THEN "Free" ELSE slot
               /\ UNCHANGED <<aStatus, aExecution, bExecution, aEvidence,
                              schedulerUp, bEligible>>

ReconnectA == /\ ~aConnected /\ aConnected' = TRUE
              /\ UNCHANGED <<slot, aStatus, aExecution, bExecution, aEvidence,
                             schedulerUp, bEligible>>

CrashScheduler == /\ schedulerUp /\ schedulerUp' = FALSE
                  /\ UNCHANGED <<slot, aStatus, aExecution, bExecution, aEvidence,
                                 aConnected, bEligible>>

RestartScheduler == /\ ~schedulerUp /\ schedulerUp' = TRUE
                    /\ slot' = IF FreeOnRestart /\ slot = "A" THEN "Free" ELSE slot
                    /\ UNCHANGED <<aStatus, aExecution, bExecution, aEvidence,
                                   aConnected, bEligible>>

ChangeEligibilityB == /\ bEligible' = ~bEligible
                      /\ UNCHANGED <<slot, aStatus, aExecution, bExecution, aEvidence,
                                     schedulerUp, aConnected>>

Next == \/ DurablyGrantA \/ DurablyGrantB \/ SpawnA \/ SpawnB
        \/ ProcessExitA \/ ProcessExitB \/ FenceUnspawnedA
        \/ OwnerProvidesEvidenceA \/ ReconcileA \/ DisconnectA \/ ReconnectA
        \/ CrashScheduler \/ RestartScheduler \/ ChangeEligibilityB

Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(ReconcileA) /\ WF_vars(DurablyGrantB) /\ WF_vars(SpawnB)

BHasStarted == bExecution \in {"Running", "Exited"}
NoOverlappingWork == ~(aExecution = "Running" /\ bExecution = "Running")
BGrantRequiresAResolution == (slot = "B") => (aStatus = "Resolved")
ProgressB == ((<>aEvidence) /\ (<>[](schedulerUp /\ bEligible))) => <>BHasStarted
====
