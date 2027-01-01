import Std

namespace Fff.Pages

-- One count per ranked file, including misses. A zero limit still returns the first nonempty file.
def consume (need : Nat) : List Nat → Nat
  | [] => 0
  | n :: ns => if need ≤ n then 1 else 1 + consume (need - n) ns

theorem included (xs : List Nat) (need i : Nat) (positive : 0 < need) :
    i < consume need xs ↔ i < xs.length ∧ (xs.take i).sum < need := by
  induction xs generalizing need i with
  | nil => simp [consume]
  | cons n ns ih =>
    cases i with
    | zero => simp [consume, positive]; split <;> omega
    | succ i =>
      simp only [consume, List.length_cons, List.take_succ_cons, List.sum_cons]
      split
      · omega
      · have h := ih (need - n) i (by omega)
        omega

theorem bounds (xs : List Nat) (need : Nat) (positive : 0 < need) :
    consume need xs ≤ xs.length ∧ (xs ≠ [] → 0 < consume need xs) := by
  have h := included xs need xs.length positive
  have z := included xs need 0 positive
  simp at h z
  exact ⟨h, fun ne => z.mpr ⟨List.length_pos_iff.mpr ne, positive⟩⟩

theorem split (xs : List Nat) (need stop : Nat) (positive : 0 < need) :
    consume need (xs.take stop) = min stop (consume need xs) := by
  suffices h : ∀ i, i < consume need (xs.take stop) ↔ i < min stop (consume need xs) by
    have a := h (consume need (xs.take stop))
    have b := h (min stop (consume need xs))
    omega
  intro i
  rw [included _ _ _ positive, Nat.lt_min, included _ _ _ positive,
    List.length_take, Nat.lt_min, List.take_take]
  by_cases h : i < stop
  · simp [h, Nat.min_eq_left (Nat.le_of_lt h)]
  · simp [h]

theorem monotone {xs ys : List Nat} (sub : xs.Sublist ys) : xs.sum ≤ ys.sum := by
  induction sub with
  | slnil => simp
  | cons a _ ih => simp only [List.sum_cons]; omega
  | cons₂ a _ ih => simp only [List.sum_cons]; omega

-- A forward worker counted the preceding batches and some files in its own batch exactly once.
theorem filled {xs seen : List Nat} {limit stop : Nat}
    (ordered : seen.Sublist (xs.take stop)) (full : limit ≤ seen.sum)
    (hit : 0 < seen.sum) : consume (max 1 limit) xs ≤ stop := by
  have h := monotone ordered
  have eq := included xs (max 1 limit) stop (by omega)
  omega

-- Taking the earliest of many page and cancellation stops keeps the same page up to cancellation.
theorem earliest (xs : List Nat) (limit abort : Nat) (stops : List Nat)
    (valid : ∀ k ∈ stops, consume (max 1 limit) xs ≤ k) :
    consume (max 1 limit) (xs.take (stops.foldr min abort)) =
      consume (max 1 limit) (xs.take abort) := by
  induction stops with
  | nil => rfl
  | cons k ks ih =>
    have earlier := valid k (by simp)
    have rest := ih (fun j hj => valid j (by simp [hj]))
    simp only [List.foldr_cons, split _ _ _ (by omega : 0 < max 1 limit)] at rest ⊢
    omega

theorem continue_batch (front back : List Nat) (need : Nat) (short : front.sum < need) :
    consume need (front ++ back) = front.length + consume (need - front.sum) back := by
  induction front generalizing need with
  | nil => simp
  | cons n ns ih =>
    rw [List.sum_cons] at short
    rw [List.cons_append, consume, if_neg (by omega), ih _ (by omega), List.sum_cons,
      List.length_cons, Nat.sub_sub]
    omega

-- After processing at least file zero, zero unambiguously marks the last page.
def cursor (offset count consumed : Nat) := if consumed < count then offset + consumed else 0

theorem resume (offset count consumed : Nat) (progress : 0 < consumed) (fits : consumed ≤ count) :
    (cursor offset count consumed = 0 ↔ consumed = count) ∧
    (consumed < count → offset < cursor offset count consumed ∧
      cursor offset count consumed + (count - consumed) = offset + count) := by
  unfold cursor
  split <;> omega

end Fff.Pages
