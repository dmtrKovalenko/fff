import Std

namespace Fff.Snapshot

-- Each rank orders one (parent directory index, relative path bytes) key.
abbrev Sorted (xs : List Nat) := xs.Pairwise (· < ·)

def separate : List Nat → List Nat → Bool
  | [], _ | _, [] => true
  | x :: xs, y :: ys =>
    if x < y then separate xs (y :: ys)
    else if y < x then separate (x :: xs) ys
    else false
termination_by xs ys => xs.length + ys.length

private theorem below {x y : Nat} {ys : List Nat}
    (h : x < y) (sorted : Sorted (y :: ys)) : x ∉ y :: ys := by
  rw [List.mem_cons]
  exact fun
    | .inl e => (Nat.ne_of_lt h) e
    | .inr mem => (Nat.lt_asymm h) ((List.pairwise_cons.mp sorted).1 x mem)

theorem scan (xs ys : List Nat) (left : Sorted xs) (right : Sorted ys) :
    separate xs ys = true ↔ ∀ k ∈ xs, k ∉ ys := by
  induction xs generalizing ys with
  | nil => simp [separate]
  | cons x xs ih =>
    induction ys with
    | nil => simp [separate]
    | cons y ys jh =>
      rw [separate]
      split
      next lt =>
        rw [ih _ (List.pairwise_cons.mp left).2 right]
        constructor
        · intro ok k mem
          rcases List.mem_cons.mp mem with rfl | tail
          · exact below lt right
          · exact ok k tail
        · exact fun ok k mem => ok k (List.mem_cons_of_mem _ mem)
      next ge =>
        split
        next gt =>
          rw [jh (List.pairwise_cons.mp right).2]
          have absent := below gt left
          constructor
          · intro ok k mem bad
            rcases List.mem_cons.mp bad with rfl | tail
            · exact absent mem
            · exact ok _ mem tail
          · exact fun ok k mem tail => ok k mem (List.mem_cons_of_mem _ tail)
        next le =>
          have equal : x = y := by omega
          subst y
          simp

theorem accepts_iff_unique (xs ys : List Nat) (left : Sorted xs) (right : Sorted ys) :
    separate xs ys = true ↔ (xs ++ ys).Nodup := by
  rw [scan _ _ left right, List.Nodup, List.pairwise_append]
  constructor
  · intro ok
    exact ⟨left.imp Nat.ne_of_lt, right.imp Nat.ne_of_lt,
      fun a ha b hb eq => ok a ha (eq.symm ▸ hb)⟩
  · exact fun ok a ha hb => ok.2.2 a ha a hb rfl

theorem fast_path {xs ys : List Nat} {x y : Nat}
    (left : Sorted (xs ++ [x])) (right : Sorted (y :: ys)) (boundary : x < y) :
    (xs ++ [x] ++ y :: ys).Nodup := by
  rw [← accepts_iff_unique _ _ left right, scan _ _ left right]
  intro k mem
  rcases List.mem_append.mp mem with before | last
  · exact below (Nat.lt_trans ((List.pairwise_append.mp left).2.2 k before x (by simp)) boundary) right
  · simp at last
    exact below (last ▸ boundary) right

end Fff.Snapshot
