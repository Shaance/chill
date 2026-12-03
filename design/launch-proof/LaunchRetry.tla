---- MODULE LaunchRetry ----
EXTENDS Naturals, FiniteSets
CONSTANT KeepCallerKey
VARIABLES stage, key, spent, launches
vars == <<stage, key, spent, launches>>

Init == /\ stage = "sent" /\ key = 0 /\ spent = {} /\ launches = 0

\* The same service writer commits this one-shot reservation before OS spawn.
Reserve == /\ stage = "sent" /\ key \notin spent
           /\ spent' = spent \cup {key} /\ stage' = "permitted"
           /\ UNCHANGED <<key, launches>>

\* launches is an observer's counter, never consulted by the service.
Spawn == /\ stage = "permitted"
         /\ launches' = launches + 1 /\ stage' = "awaitingAck"
         /\ UNCHANGED <<key, spent>>

Acknowledge == /\ stage = "awaitingAck" /\ stage' = "confirmed"
               /\ UNCHANGED <<key, spent, launches>>

\* The caller cannot distinguish these two failures. The permit is lost.
LoseContact == /\ stage \in {"permitted","awaitingAck"} /\ stage' = "disconnected"
               /\ UNCHANGED <<key, spent, launches>>

Resubmit == /\ stage = "disconnected" /\ stage' = "sent"
            /\ key' = IF KeepCallerKey THEN key ELSE 1
            /\ UNCHANGED <<spent, launches>>

Recover == /\ stage = "sent" /\ key \in spent /\ stage' = "unknown"
           /\ UNCHANGED <<key, spent, launches>>

Done == /\ stage \in {"confirmed","unknown"} /\ UNCHANGED vars

Next == Reserve \/ Spawn \/ Acknowledge \/ LoseContact \/ Resubmit \/ Recover \/ Done
AtMostOneLaunch == launches <= 1
====
