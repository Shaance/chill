---- MODULE OwnedGroup ----
EXTENDS Naturals

CONSTANT Mutation
VARIABLES kernel, owner, trace

vars == <<kernel, owner, trace>>

Init ==
    /\ kernel = [leader |-> "running", helper |-> "not started", reused |-> FALSE]
    /\ owner = [available |-> TRUE, exitSeen |-> FALSE, capturesDone |-> FALSE,
                 scan |-> "unknown", term |-> "not requested",
                 absenceSeen |-> FALSE, released |-> FALSE]
    /\ trace = [terms |-> 0, unauthorizedTerm |-> FALSE, foreignTerm |-> FALSE,
                 termWithHelper |-> FALSE, missedHelper |-> FALSE, busyAfterReap |-> FALSE]

OriginalGroupExists == kernel.leader # "reaped" \/ kernel.helper = "alive"
CanSignal == owner.available /\ kernel.leader # "reaped"

StartHelper ==
    /\ kernel.helper = "not started"
    /\ kernel.leader = "running"
    /\ kernel' = [kernel EXCEPT !.helper = "alive"]
    /\ UNCHANGED <<owner, trace>>

LeaderExits ==
    /\ kernel.leader = "running"
    /\ kernel' = [kernel EXCEPT !.leader = "exited"]
    /\ UNCHANGED <<owner, trace>>

HelperExits ==
    /\ kernel.helper = "alive"
    /\ kernel' = [kernel EXCEPT !.helper = "exited"]
    /\ UNCHANGED <<owner, trace>>

ObserveExit ==
    /\ owner.available /\ kernel.leader = "exited"
    /\ owner' = [owner EXCEPT !.exitSeen = TRUE]
    /\ UNCHANGED <<kernel, trace>>

FinishCaptures ==
    /\ owner.available
    /\ owner' = [owner EXCEPT !.capturesDone = TRUE]
    /\ UNCHANGED <<kernel, trace>>

\* The inventory can miss a helper or keep holding even with no helper.
\* The scheduler scans and, on an empty report, reaps before serving another request.
ScanAndReap ==
    /\ owner.available /\ owner.exitSeen /\ owner.capturesDone /\ kernel.leader = "exited"
    /\ \E sample \in {"empty", "held"}:
        /\ owner' = [owner EXCEPT !.scan = sample]
        /\ kernel' = [kernel EXCEPT !.leader = IF sample = "empty" THEN "reaped" ELSE @]
        /\ trace' = [trace EXCEPT !.missedHelper =
                      @ \/ (sample = "empty" /\ kernel.helper = "alive")]

LoseOwner ==
    /\ owner.available /\ ~owner.released
    /\ owner' = [owner EXCEPT !.available = FALSE]
    /\ UNCHANGED <<kernel, trace>>

ReapOrphan ==
    /\ kernel.leader = "exited" /\ ~owner.available
    /\ kernel' = [kernel EXCEPT !.leader = "reaped"]
    /\ UNCHANGED <<owner, trace>>

ReuseNumber ==
    /\ ~OriginalGroupExists
    /\ kernel' = [kernel EXCEPT !.reused = TRUE]
    /\ UNCHANGED <<owner, trace>>

SendTerm ==
    /\ ~owner.released
    /\ owner.term = "not requested" \/ (Mutation = "RepeatTerm" /\ owner.term = "failed")
    /\ CanSignal
        \/ (Mutation = "CachedAfterReap" /\ owner.available /\ kernel.leader = "reaped")
        \/ (Mutation = "CachedAfterLoss" /\ ~owner.available)
    /\ \E accepted \in IF OriginalGroupExists \/ kernel.reused THEN BOOLEAN ELSE {FALSE}:
        /\ owner' = [owner EXCEPT !.term = IF accepted THEN "accepted" ELSE "failed"]
        \* The ghost counter saturates at two. Neither signalling guard reads it.
        /\ trace' = [trace EXCEPT !.terms = IF @ = 0 THEN 1 ELSE 2,
                     !.unauthorizedTerm = @ \/ ~CanSignal,
                     !.foreignTerm = @ \/ (accepted /\ kernel.reused),
                     !.termWithHelper = @ \/ (accepted /\ owner.exitSeen /\ kernel.leader = "exited"
                                               /\ owner.scan = "held" /\ kernel.helper = "alive")]
    /\ UNCHANGED kernel

ProbeGroup ==
    /\ owner.available /\ kernel.leader = "reaped" /\ owner.capturesDone /\ ~owner.released
    /\ owner' = [owner EXCEPT !.absenceSeen = @ \/ ~(OriginalGroupExists \/ kernel.reused)]
    /\ trace' = [trace EXCEPT !.busyAfterReap = @ \/ kernel.helper = "alive"]
    /\ UNCHANGED kernel

Release ==
    /\ owner.available /\ kernel.leader = "reaped" /\ owner.capturesDone
    /\ IF Mutation = "TrustScan" THEN owner.scan = "empty" ELSE owner.absenceSeen
    /\ owner' = [owner EXCEPT !.released = TRUE]
    /\ UNCHANGED <<kernel, trace>>

Next == StartHelper \/ LeaderExits \/ HelperExits \/ ObserveExit \/ FinishCaptures
        \/ ScanAndReap \/ LoseOwner \/ ReapOrphan \/ ReuseNumber \/ SendTerm \/ ProbeGroup \/ Release
Spec == Init /\ [][Next]_vars

NoUnauthorizedTerm == ~trace.unauthorizedTerm
NoForeignTerm == ~trace.foreignTerm
TermAtMostOnce == trace.terms <= 1
ReleaseAfterQuiescence == owner.released => ~OriginalGroupExists
ReleaseWithOwnerAndCaptures == owner.released => owner.available /\ owner.capturesDone

\* Reachability check: the stable design can finish despite an empty scan with a surviving helper.
NoRecoveryAfterMiss ==
    ~(owner.released /\ trace.termWithHelper /\ trace.missedHelper /\ trace.busyAfterReap)
====
