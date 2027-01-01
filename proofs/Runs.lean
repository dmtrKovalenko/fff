import Std

namespace Fff.Runs

-- A smaller key comes first. Equal keys retain the original file order.
abbrev Row (α : Type) := Nat × α
def atRank {α : Type} (k : Nat) (rows : List (Row α)) :=
  rows.filter fun r => r.1 == k

def Stable {α : Type} (xs ys : List (Row α)) : Prop :=
  ys.Pairwise (fun a b => a.1 ≤ b.1) ∧ ∀ k, atRank k ys = atRank k xs

def expand (rs : List (Row (List Nat))) : List (Row Nat) :=
  rs.flatMap fun r => r.2.map (Prod.mk r.1)

theorem bounded {α : Type} (rs : List α) (cap : Nat)
    (ok : (rs.take (cap + 1)).length ≤ cap) : rs.take (cap + 1) = rs := by
  rw [List.length_take] at ok
  apply List.take_of_length_le
  omega

theorem at_rank (rs : List (Row (List Nat))) (k : Nat) :
    atRank k (expand rs) = expand (atRank k rs) := by
  induction rs with
  | nil => rfl
  | cons r rs ih =>
    unfold atRank expand at ih ⊢
    by_cases eq : r.1 = k <;> simp [eq, ih]

theorem ordered (rs : List (Row (List Nat))) (h : rs.Pairwise (fun a b => a.1 ≤ b.1)) :
    (expand rs).Pairwise (fun a b => a.1 ≤ b.1) := by
  induction rs with
  | nil => simp [expand]
  | cons r rs ih =>
    rw [List.pairwise_cons] at h
    unfold expand
    rw [List.flatMap_cons, List.pairwise_append]
    refine ⟨?_, ih h.2, ?_⟩
    · rw [List.pairwise_map, List.pairwise_iff_getElem]
      exact fun _ _ _ _ _ => Nat.le_refl _
    · intro x hx y hy
      obtain ⟨_, _, rfl⟩ := List.mem_map.mp hx
      obtain ⟨s, hs, hy⟩ := List.mem_flatMap.mp hy
      obtain ⟨_, _, rfl⟩ := List.mem_map.mp hy
      exact h.1 s hs

theorem stable {rs sorted : List (Row (List Nat))} (h : Stable rs sorted) :
    Stable (expand rs) (expand sorted) := by
  refine ⟨ordered sorted h.1, fun k => ?_⟩
  rw [at_rank, at_rank, h.2 k]

private theorem head_le {α : Type} {x y : Row α} {xs ys : List (Row α)}
    (h : (x :: xs).Pairwise (fun a b => a.1 ≤ b.1))
    (same : ∀ k, atRank k (x :: xs) = atRank k (y :: ys)) : x.1 ≤ y.1 := by
  have inGroup : y ∈ atRank y.1 (x :: xs) := by rw [same]; simp [atRank]
  have mem := (List.mem_filter.mp inGroup).1
  rcases List.mem_cons.mp mem with eq | hy
  · simp [eq]
  · exact (List.pairwise_cons.mp h).1 y hy

theorem unique {α : Type} {xs ys : List (Row α)}
    (left : xs.Pairwise (fun a b => a.1 ≤ b.1))
    (right : ys.Pairwise (fun a b => a.1 ≤ b.1))
    (same : ∀ k, atRank k xs = atRank k ys) : xs = ys := by
  induction xs generalizing ys with
  | nil =>
    cases ys with
    | nil => rfl
    | cons y ys => simpa [atRank] using same y.1
  | cons x xs ih =>
    cases ys with
    | nil => simpa [atRank] using same x.1
    | cons y ys =>
      have key := Nat.le_antisymm (head_le left same)
        (head_le right (fun k => (same k).symm))
      have eq : x = y := by
        have atX := same x.1
        simp [atRank, ← key] at atX
        exact atX.1
      subst y
      congr 1
      apply ih (List.pairwise_cons.mp left).2 (List.pairwise_cons.mp right).2
      intro k
      by_cases e : x.1 = k <;> simpa [atRank, e] using same k

theorem same_order {rs sorted : List (Row (List Nat))} {rows : List (Row Nat)}
    (runs : Stable rs sorted) (files : Stable (expand rs) rows) : expand sorted = rows := by
  have h := stable runs
  exact unique h.1 files.1 (fun k => (h.2 k).trans (files.2 k).symm)

private theorem ordered_filter {α : Type} (key : α → Nat) (stop : Nat)
    {xs : List α} (ordered : xs.Pairwise (fun a b => key a ≤ key b)) :
    xs.takeWhile (fun x => key x < stop) = xs.filter (fun x => key x < stop) := by
  induction xs with
  | nil => rfl
  | cons a xs ih =>
    obtain ⟨front, tail⟩ := List.pairwise_cons.mp ordered
    by_cases h : key a < stop
    · simp [h, ih tail]
    · have skip : xs.filter (fun x => key x < stop) = [] := by
        apply List.filter_eq_nil_iff.mpr
        intro b hb
        simp [Nat.le_trans (Nat.le_of_not_lt h) (front b hb)]
      simp [h, skip]

private theorem one_per_rank {α : Type} {xs ys : List (Row α)} (k : Nat)
    (ordered : xs.Pairwise (fun a b => a.1 < b.1)) (p : ys.Perm xs) :
    atRank k ys = atRank k xs := by
  have h : (atRank k ys).Perm (atRank k xs) := p.filter _
  have seq : (atRank k xs).Pairwise (fun a b => a.1 < b.1) := ordered.filter _
  have keys : ∀ x ∈ atRank k xs, x.1 = k := by simp [atRank]
  generalize atRank k xs = zs at h seq keys ⊢
  match zs with
  | [] => exact h.eq_nil
  | [_] => exact h.eq_singleton
  | a :: b :: rest =>
    have lt := (List.pairwise_cons.mp seq).1 b (by simp)
    rw [keys a (by simp), keys b (by simp)] at lt
    exact (Nat.lt_irrefl k lt).elim

def hits {α : Type} (visit : Nat → Option α) (indices : List Nat) :=
  indices.filterMap fun i => (visit i).map (Prod.mk i)

-- Only files before the first skipped index must have finished.
theorem restore {α : Type} (visit ran : Nat → Option α) (stop : Nat)
    {ids schedule : List Nat} {batch : List (Row α)}
    (ordered : ids.Pairwise (· < ·)) (jobs : schedule.Perm ids)
    (done : ∀ i, i < stop → ran i = visit i)
    (outputs : batch.Perm (hits ran schedule))
    (sorted : batch.Pairwise (fun a b => a.1 ≤ b.1)) :
    batch.takeWhile (fun r => r.1 < stop) =
      hits visit (ids.takeWhile (fun i => i < stop)) := by
  rw [ordered_filter Prod.fst stop sorted,
    ordered_filter (fun i => i) stop (ordered.imp Nat.le_of_lt)]
  have increasing : (hits visit (ids.filter (fun i => i < stop))).Pairwise
      (fun a b => a.1 < b.1) := by
    rw [hits, List.pairwise_filterMap]
    apply (ordered.filter _).imp
    intro i j lt a ha b hb
    cases h : visit i <;> simp [h] at ha
    cases h' : visit j <;> simp [h'] at hb
    subst a b
    exact lt
  have same : (hits ran ids).filter (fun r => r.1 < stop) =
      hits visit (ids.filter (fun i => i < stop)) := by
    rw [hits, List.filter_filterMap, hits, List.filterMap_filter]
    congr 1
    funext i
    by_cases h : i < stop
    · rw [done i h]
      cases visit i <;> simp [h]
    · cases ran i <;> simp [h, Nat.le_of_not_lt h]
  have p : batch.Perm (hits ran ids) := outputs.trans (jobs.filterMap _)
  have keep := p.filter (fun r => decide (r.1 < stop))
  rw [same] at keep
  exact unique (sorted.filter _) (increasing.imp Nat.le_of_lt)
    (fun k => one_per_rank k increasing keep)

end Fff.Runs
