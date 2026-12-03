---- MODULE QueuedCancellation ----
CONSTANT Mutation
VARIABLES phase, up, permit, granted, cancelled, spawned
vars == <<phase, up, permit, granted, cancelled, spawned>>

\* One accepted identity. granted and cancelled remember which commits occurred.
Init == /\ phase = "queued" /\ up = TRUE
        /\ permit = FALSE /\ granted = FALSE /\ cancelled = FALSE /\ spawned = FALSE

Grant == /\ up /\ phase = "queued"
         /\ phase' = "granted" /\ permit' = TRUE /\ granted' = TRUE
         /\ UNCHANGED <<up, cancelled, spawned>>

Cancel == /\ up
          /\ (phase = "queued" \/ (Mutation = "LateCancel" /\ phase = "granted"))
          /\ phase' = "cancelled" /\ cancelled' = TRUE
          /\ UNCHANGED <<up, permit, granted, spawned>>

Spawn == /\ up /\ permit
         /\ permit' = FALSE /\ spawned' = TRUE
         /\ UNCHANGED <<phase, up, granted, cancelled>>

Crash == /\ up /\ up' = FALSE /\ permit' = FALSE
         /\ UNCHANGED <<phase, granted, cancelled, spawned>>

Restart == /\ ~up /\ up' = TRUE
           /\ phase' = IF phase = "queued" THEN "abandoned" ELSE phase
           /\ UNCHANGED <<permit, granted, cancelled, spawned>>

\* Same ID and invocation read the terminal record. The mutant opens a new queue entry.
Retry == /\ up /\ phase = "cancelled"
         /\ phase' = IF Mutation = "RetryRequeues" THEN "queued" ELSE phase
         /\ UNCHANGED <<up, permit, granted, cancelled, spawned>>

\* A late cancel is refused. A repeat cancellation only reads the original result.
CancelWithoutCommit == /\ up /\ phase # "queued" /\ UNCHANGED vars

Next == Grant \/ Cancel \/ Spawn \/ Crash \/ Restart \/ Retry \/ CancelWithoutCommit
Spec == Init /\ [][Next]_vars

GrantAndCancelAreExclusive == ~(granted /\ cancelled)
CancelledRemainsTerminal == cancelled => phase = "cancelled"
CancelledNeverSpawns == ~(cancelled /\ spawned)
====
