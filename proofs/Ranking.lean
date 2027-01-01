import Std

namespace Fff.Ranking

-- Rank zero comes first. The rank incorporates all tie breakers.
def below (r : Nat) (xs : List Nat) := (xs.filter (· < r)).length

private theorem mono {a b : Nat} (xs : List Nat) (le : a ≤ b) :
    below a xs ≤ below b xs := by
  unfold below
  induction xs with
  | nil => simp
  | cons t xs ih =>
    by_cases ta : t < a
    · simpa [ta, Nat.lt_of_lt_of_le ta le] using ih
    · by_cases tb : t < b
      · simp [ta, tb]
        omega
      · simpa [ta, tb] using ih

def Preserves (k : Nat) (xs best : List Nat) : Prop :=
  ∀ r, min k (below r xs) = min k (below r best)

theorem unchanged (k : Nat) (xs : List Nat) : Preserves k xs xs := fun _ => rfl

theorem combine {k : Nat} {a b c d : List Nat}
    (left : Preserves k a b) (right : Preserves k c d) :
    Preserves k (a ++ c) (b ++ d) := by
  intro r
  have h := left r
  have i := right r
  unfold below at *
  rw [List.filter_append, List.length_append, List.filter_append, List.length_append]
  omega

-- The current cutoff is still valid as more candidates accumulate.
theorem reject {k cutoff x : Nat} {xs best : List Nat}
    (kept : Preserves k xs best) (enough : k ≤ below (cutoff + 1) best)
    (worse : cutoff ≤ x) : Preserves k (xs ++ [x]) best := by
  intro r
  have h := kept r
  by_cases hr : x < r
  · have many := Nat.le_trans enough (mono (a := cutoff + 1) (b := r) best (by omega))
    simp [below, hr] at h many ⊢
    omega
  · simpa [below, hr] using h

-- A selection may rearrange both sides of the pivot.
theorem select {k : Nat} {xs best front back : List Nat}
    (kept : Preserves k xs best) (perm : best.Perm (front ++ back))
    (full : front.length = k)
    (ordered : ∀ a ∈ front, ∀ b ∈ back, a ≤ b) : Preserves k xs front := by
  intro r
  rw [kept r]
  unfold below
  rw [(perm.filter (· < r)).length_eq, List.filter_append, List.length_append]
  by_cases lower : ∃ b ∈ back, b < r
  · obtain ⟨b, hb, small⟩ := lower
    have h : front.filter (· < r) = front := by
      apply List.filter_eq_self.mpr
      intro a ha
      exact decide_eq_true (Nat.lt_of_le_of_lt (ordered a ha b hb) small)
    rw [h, full]
    omega
  · have h : back.filter (· < r) = [] := by
      simp [List.filter_eq_nil_iff]
      exact fun b hb => Nat.le_of_not_gt (fun lt => lower ⟨b, hb, lt⟩)
    simp [h]

private theorem occurs (xs : List Nat) (r : Nat) :
    r ∈ xs ↔ below r xs < below (r + 1) xs := by
  induction xs with
  | nil => simp [below]
  | cons x xs ih =>
    rw [List.mem_cons, ih]
    unfold below
    by_cases lt : x < r
    · simp [lt, show x < r + 1 by omega, show r ≠ x by omega]
    · by_cases same : x = r
      · subst x
        have sub : below r xs ≤ below (r + 1) xs := mono xs (Nat.le_succ r)
        unfold below at sub
        simp
        omega
      · simp [lt, show ¬x < r + 1 by omega, show r ≠ x by omega]

def visible (offset limit r : Nat) (xs : List Nat) : Prop :=
  r ∈ xs ∧ offset ≤ below r xs ∧ (limit = 0 ∨ below r xs < offset + limit)

-- A zero limit means return everything, so Rust bypasses the shortlist.
theorem page {offset limit r : Nat} {xs best : List Nat} (finite : 0 < limit)
    (kept : Preserves (offset + limit) xs best) :
    visible offset limit r xs ↔ visible offset limit r best := by
  unfold visible
  rw [occurs, occurs]
  have atRank := kept r
  have next := kept (r + 1)
  omega

-- Clamping to the number of results also absorbs saturating addition.
theorem bounds (offset limit count top i : Nat) (fits : count ≤ top) (inside : i < count) :
    let start := min offset count
    let stop := if limit = 0 then count else min (min top (start + limit)) count
    (start ≤ i ∧ i < stop) ↔ offset ≤ i ∧ (limit = 0 ∨ i < offset + limit) := by
  dsimp
  split <;> omega

end Fff.Ranking
