; Exploratory persistence cuts for two already-held jobs, not a storage format.
(set-logic ALL)
(set-option :produce-models true)
(set-option :timeout 5000)

(declare-datatypes () ((Job A B)
                       (Decision NoDecision Visible Durable)
                       (Scalar Missing ExactA ExactB Stale Corrupt)
                       (Action Idle Begin Stage Confirm Retire Crash Replay Legacy)
                       (Entry (entry (pending Bool) (decision Decision) (held Bool)))
                       (State (state (a Entry) (b Entry) (online Bool) (crashed Bool)))))
(declare-const authorizedA Bool)
(declare-const authorizedB Bool)
; 0 stable, 1 overwrite on begin, 2 clear on other's retire,
; 3 clear before durable, 4 apply A's legacy proof to B.
(declare-const fault Int)

(define-fun get ((s State) (j Job)) Entry (ite (= j A) (a s) (b s)))
(define-fun put ((s State) (j Job) (e Entry)) State
  (ite (= j A) (state e (b s) (online s) (crashed s))
               (state (a s) e (online s) (crashed s))))
(define-fun clear ((e Entry)) Entry (entry false (decision e) (held e)))
(define-fun recovered ((e Entry) (retain-visible Bool)) Entry
  (entry (pending e)
         (ite (and (= (decision e) Visible) (not retain-visible)) NoDecision (decision e))
         (held e)))
(define-fun retire ((s State) (j Job)) State (put s j (entry false Durable false)))
(define-fun authorized ((j Job)) Bool (ite (= j A) authorizedA authorizedB))
(define-fun settled ((s State) (j Job)) Bool
  (and (held (get s j)) (pending (get s j)) (= (decision (get s j)) Durable) (authorized j)))
(define-fun matches ((j Job) (m Scalar)) Bool
  (or (and (= j A) (= m ExactA)) (and (= j B) (= m ExactB))))

(define-fun step ((s State) (t State) (op Action) (j Job) (m Scalar)
                  (retain-a Bool) (retain-b Bool)) Bool
  (let ((e (get s j)))
    (or
      (and (= op Idle) (= t s))
      (and (= op Crash) (online s) (not (crashed s))
           (= t (state (recovered (a s) retain-a) (recovered (b s) retain-b) false true)))
      (and (= op Replay) (not (online s)) (= t (state (a s) (b s) true (crashed s))))
      (and (online s)
        (or
          (and (= op Begin) (held e) (not (pending e)) (= (decision e) NoDecision)
               (= t (put (ite (and (= fault 1) (= j A)) (put s B (clear (b s))) s)
                         j (entry true NoDecision true))))
          (and (= op Stage) (held e) (pending e) (authorized j) (= (decision e) NoDecision)
               (= t (put s j (entry true Visible true))))
          (and (= op Confirm) (held e) (pending e) (authorized j) (= (decision e) Visible)
               (= t (put s j (ite (and (= fault 3) (= j A))
                                  (clear e) (entry true Durable true)))))
          (and (= op Retire) (settled s j)
               (= t (ite (and (= fault 2) (= j A)) (put (retire s A) B (clear (b s))) (retire s j))))
          ; Missing, stale, corrupt or wrong-job legacy data gives no authority.
          (and (= op Legacy)
               (= t (ite (and (= fault 4) (= j B) (matches A m) (settled s A))
                         (put s B (entry false (decision (b s)) false))
                         (ite (and (matches j m) (settled s j)) (retire s j) s)))))))))

; P1: releasing a slot needs its own durable terminal decision and prior exact
; intent. Even while a slot stays held, confirming cannot discard its only
; pending intent before durability. Authorization can be an operator attestation.
(define-fun p1-job ((s State) (t State) (j Job)) Bool
  (=> (and (held (get s j)) (not (held (get t j))))
      (and (settled s j) (= (decision (get t j)) Durable))))
(define-fun p1 ((s State) (t State) (op Action) (j Job)) Bool
  (and (p1-job s t A) (p1-job s t B)
       (=> (and (= op Confirm) (pending (get s j)) (not (pending (get t j))))
           (= (decision (get t j)) Durable))))

; P2: A's operations, crash and replay cannot lose B's unresolved pending intent.
(define-fun p2 ((s State) (t State)) Bool
  (=> (and (pending (b s)) (not (= (decision (b s)) Durable))) (pending (b t))))

; P3: a legacy read has only authority for its exact retained attempt with a
; confirmed decision. Standard exact evidence can still progress independently.
(define-fun p3 ((s State) (t State) (op Action) (j Job) (m Scalar)) Bool
  (=> (= op Legacy)
      (and
        (=> (not (= (a s) (a t)))
            (and (= j A) (= m ExactA) (settled s A)))
        (=> (not (= (b s) (b t)))
            (and (= j B) (= m ExactB) (settled s B))))))

(declare-fun s (Int) State)
(declare-fun op (Int) Action)
(declare-fun target (Int) Job)
(declare-fun marker (Int) Scalar)
(declare-fun keep-a (Int) Bool)
(declare-fun keep-b (Int) Bool)
(define-fun edge ((i Int)) Bool
  (step (s i) (s (+ i 1)) (op i) (target i) (marker i) (keep-a i) (keep-b i)))
(define-fun at ((i Int) (event Action) (j Job)) Bool (and (= (op i) event) (= (target i) j)))
(define-fun ok1 ((i Int)) Bool (p1 (s i) (s (+ i 1)) (op i) (target i)))
(define-fun ok2 ((i Int)) Bool (p2 (s i) (s (+ i 1))))
(define-fun ok3 ((i Int)) Bool (p3 (s i) (s (+ i 1)) (op i) (target i) (marker i)))

(assert (= (s 0) (state (entry false NoDecision true) (entry false NoDecision true) true false)))
(assert (and (edge 0) (edge 1) (edge 2) (edge 3) (edge 4)
             (edge 5) (edge 6) (edge 7) (edge 8) (edge 9)))

(echo "stable P1: early or unauthorized release")
(push)
(assert (= fault 0))
(assert (not (and (ok1 0) (ok1 1) (ok1 2) (ok1 3) (ok1 4)
                  (ok1 5) (ok1 6) (ok1 7) (ok1 8) (ok1 9))))
(check-sat)
(pop)

(echo "stable P2: losing B while unresolved")
(push)
(assert (= fault 0))
(assert (not (and (ok2 0) (ok2 1) (ok2 2) (ok2 3) (ok2 4)
                  (ok2 5) (ok2 6) (ok2 7) (ok2 8) (ok2 9))))
(check-sat)
(pop)

(echo "stable P3: legacy read releases the wrong attempt")
(push)
(assert (= fault 0))
(assert (not (and (ok3 0) (ok3 1) (ok3 2) (ok3 3) (ok3 4)
                  (ok3 5) (ok3 6) (ok3 7) (ok3 8) (ok3 9))))
(check-sat)
(pop)

(echo "witness: two pending releases survive crash and settle independently")
(push)
(assert (and (= fault 0) authorizedA authorizedB
             (at 0 Begin B) (at 1 Begin A) (at 2 Stage A) (at 3 Crash A) (keep-a 3)
             (at 4 Replay A) (at 5 Confirm A) (at 6 Legacy A) (= (marker 6) ExactA)
             (at 7 Stage B) (at 8 Confirm B) (at 9 Retire B)))
(assert (and (held (a (s 3))) (held (b (s 3))) (pending (a (s 3))) (pending (b (s 3)))
             (not (online (s 4))) (= (decision (a (s 5))) Visible)
             (pending (a (s 5))) (held (a (s 5))) (pending (b (s 5))) (held (b (s 5)))
             (not (held (a (s 7)))) (= (decision (a (s 7))) Durable)
             (held (b (s 7))) (pending (b (s 7))) (= (decision (b (s 7))) NoDecision)
             (not (held (a (s 10)))) (not (held (b (s 10)))) (= (decision (b (s 10))) Durable)))
(check-sat)
(pop)

(echo "mutant 1: beginning A overwrites pending B")
(push)
(assert (and (= fault 1) (at 0 Begin B) (at 1 Begin A) (not (ok2 1))
             (at 2 Crash A) (at 3 Replay A)
             (online (s 4)) (held (b (s 4))) (not (pending (b (s 4))))
             (= (decision (b (s 4))) NoDecision)))
(check-sat)
(pop)

(echo "mutant 2: retiring A clears pending B")
(push)
(assert (and (= fault 2) authorizedA (at 0 Begin B) (at 1 Begin A) (at 2 Stage A)
             (at 3 Confirm A) (at 4 Retire A) (not (ok2 4))
             (at 5 Crash A) (at 6 Replay A)
             (online (s 7)) (not (held (a (s 7)))) (= (decision (a (s 7))) Durable)
             (held (b (s 7))) (not (pending (b (s 7)))) (= (decision (b (s 7))) NoDecision)))
(check-sat)
(pop)

(echo "mutant 3: early clear leaves A held without its marker after crash")
(push)
(assert (and (= fault 3) authorizedA (at 0 Begin A) (at 1 Stage A) (at 2 Confirm A)
             (not (ok1 2)) (at 3 Crash A) (not (keep-a 3)) (at 4 Replay A)
             (online (s 5)) (held (a (s 5))) (not (pending (a (s 5))))
             (= (decision (a (s 5))) NoDecision)))
(check-sat)
(pop)

(echo "mutant 4: A's legacy decision releases unresolved B")
(push)
(assert (and (= fault 4) authorizedA (at 0 Begin B) (at 1 Begin A) (at 2 Stage A)
             (at 3 Confirm A) (at 4 Legacy B) (= (marker 4) ExactA) (not (ok3 4))
             (held (a (s 5))) (not (held (b (s 5)))) (= (decision (b (s 5))) NoDecision)))
(check-sat)
(pop)
