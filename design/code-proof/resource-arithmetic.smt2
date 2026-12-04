; Full-width integer model of the second-grant resource comparisons.
(set-logic QF_LIA)
(define-fun u32max () Int 4294967295)
(define-fun u64mod () Int 18446744073709551616)
(define-fun u64max () Int (- u64mod 1))
(define-fun u128mod () Int 340282366920938463463374607431768211456)
(define-fun positive-u64 ((x Int)) Bool (<= 1 x u64max))

(declare-const a Int)
(declare-const b Int)
(declare-const floor Int)
(declare-const free Int)
(declare-const budget Int)
(assert (and (positive-u64 a) (positive-u64 b) (positive-u64 floor)
             (positive-u64 budget) (<= 0 free u64max)))
(define-fun scratch () Int (+ a b))
(define-fun required () Int (+ floor scratch))
(define-fun checked-disk-fits () Bool
  (and (<= scratch u64max)
       (<= (+ floor (mod scratch u64mod)) u64max)
       (<= (mod (+ floor (mod scratch u64mod)) u64mod) free)))

(echo "checked sums agree with the exact combined disk requirement")
;; EXPECT checked sums agree with the exact combined disk requirement
(push)
(assert (distinct checked-disk-fits (<= required free)))
(check-sat)
;; EXPECT unsat
(pop)

(echo "the three u64 memory inputs fit widened inclusive comparison")
;; EXPECT the three u64 memory inputs fit widened inclusive comparison
(push)
(assert (distinct (<= (mod required u128mod) budget) (<= required budget)))
(check-sat)
;; EXPECT unsat
(pop)

(echo "maximum representable disk equality admits")
;; EXPECT maximum representable disk equality admits
(push)
(assert (and (= floor 1) (= free u64max) (= required free) checked-disk-fits))
(check-sat)
;; EXPECT sat
(pop)

; Four nonnegative u32 CPU deltas. Products use the largest allowed factor.
(declare-const idle Int)
(declare-const user Int)
(declare-const system Int)
(declare-const nice Int)
(define-fun total () Int (+ idle user system nice))
(echo "CPU basis point products fit u64")
;; EXPECT CPU basis point products fit u64
(push)
(assert (and (<= 0 idle u32max) (<= 0 user u32max)
             (<= 0 system u32max) (<= 0 nice u32max)))
(assert (or (>= (* idle 10000) u64mod) (>= (* total 10000) u64mod)))
(check-sat)
;; EXPECT unsat
(pop)

; A rate side is bounded above by substituting each other factor's maximum.
; Both directions use the same widths. Proof remains linear in the inputs.
(declare-const pages Int)
(declare-const limit Int)
(echo "both paging rate products fit u128")
;; EXPECT both paging rate products fit u128
(push)
(assert (and (<= 0 pages u64max) (<= 0 limit u64max)))
(assert (or (>= (* pages u32max 1000000) u128mod)
            (>= (* limit 12000000) u128mod)))
(check-sat)
;; EXPECT unsat
(pop)

; Floor MAX plus two scratch bytes wraps to 1, which actual free space
; could satisfy. Scratch that already overflowed is rejected at its own add.
(echo "mutation wrapping floor plus scratch wrongly admits")
;; EXPECT mutation wrapping floor plus scratch wrongly admits
(push)
(assert (and (= floor u64max) (= a 1) (= b 1) (= free 1)))
(assert (and (not checked-disk-fits) (<= (mod required u64mod) free)))
(check-sat)
;; EXPECT sat
(pop)

(echo "mutation flooring the measured paging rate wrongly admits")
;; EXPECT mutation flooring the measured paging rate wrongly admits
(push)
(define-fun scaled-byte-delta () Int (* 1 4096 1000000))
(assert (> scaled-byte-delta (* 2730 1500000)))
(assert (<= (div scaled-byte-delta 1500000) 2730))
(check-sat)
;; EXPECT sat
(pop)
