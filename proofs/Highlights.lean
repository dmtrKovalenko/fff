import Std

namespace Fff.Highlights

structure Span where
  start : Nat
  stop : Nat
  nonempty : start < stop

def contains (p : Nat) (s : Span) := s.start ≤ p ∧ p < s.stop
def covers (p : Nat) (xs : List Span) := ∃ s ∈ xs, contains p s

-- Keep the most recent run at the head of the list.
def push (c : Span) : List Span → List Span
  | [] => [c]
  | s :: rest =>
    if h : s.start ≤ c.start ∧ c.start ≤ s.stop then
      have hs := s.nonempty
      have hc := c.nonempty
      ⟨s.start, max s.stop c.stop, by omega⟩ :: rest
    else c :: s :: rest

private theorem head (p : Nat) (s : Span) (rest : List Span) :
    covers p (s :: rest) ↔ contains p s ∨ covers p rest := by
  simp [covers]

theorem adjacent (p : Nat) (c : Span) (xs : List Span) :
    covers p (push c xs) ↔ contains p c ∨ covers p xs := by
  cases xs with
  | nil => simp [push, covers]
  | cons s rest =>
    by_cases same : s.start ≤ c.start ∧ c.start ≤ s.stop
    · have hs := s.nonempty
      have hc := c.nonempty
      simp only [push, dif_pos same, head]
      by_cases earlier : covers p rest
      · simp [earlier]
      · simp [earlier, contains]
        omega
    · simp [push, same, head]

-- Each sorted byte index maps to its entire UTF-8 character. The first invalid index ends the scan.
def scan (atIndex : Nat → Option Span) : List Nat → List Span → List Span
  | [], runs => runs
  | i :: tail, runs =>
    match atIndex i with
    | none => runs
    | some c => scan atIndex tail (push c runs)

theorem exact_bytes (atIndex : Nat → Option Span)
    (past : ∀ i j, i ≤ j → atIndex i = none → atIndex j = none)
    (p : Nat) (indices : List Nat) (sorted : indices.Pairwise (· ≤ ·)) (runs : List Span) :
    covers p (scan atIndex indices runs) ↔
    covers p runs ∨ ∃ i ∈ indices, ∃ c, atIndex i = some c ∧ contains p c := by
  induction indices generalizing runs with
  | nil => simp [scan]
  | cons i tail ih =>
    obtain ⟨first, rest⟩ := List.pairwise_cons.mp sorted
    cases h : atIndex i with
    | none =>
      rw [scan, h]
      constructor
      · exact Or.inl
      · rintro (old | ⟨j, hj, c, valid, _⟩)
        · exact old
        · have le : i ≤ j := by
            rcases List.mem_cons.mp hj with rfl | m
            · exact Nat.le_refl _
            · exact first j m
          rw [past i j le h] at valid
          contradiction
    | some c =>
      simp only [scan, h, ih rest, adjacent]
      simp [h, or_assoc, or_left_comm]

theorem union (atIndex : Nat → Option Span)
    (past : ∀ i j, i ≤ j → atIndex i = none → atIndex j = none)
    (terms : List (List Nat)) (indices : List Nat) (sorted : indices.Pairwise (· ≤ ·))
    (same : ∀ i, i ∈ indices ↔ i ∈ terms.flatten) (p : Nat) :
    covers p (scan atIndex indices []) ↔
    ∃ term ∈ terms, ∃ i ∈ term, ∃ c, atIndex i = some c ∧ contains p c := by
  rw [exact_bytes atIndex past p indices sorted]
  constructor
  · rintro (prior | ⟨i, hi, c, pos, hit⟩)
    · simp [covers] at prior
    · obtain ⟨term, member, inside⟩ := List.mem_flatten.mp ((same i).mp hi)
      exact ⟨term, member, i, inside, c, pos, hit⟩
  · rintro ⟨term, member, i, inside, c, pos, hit⟩
    exact Or.inr ⟨i, (same i).mpr (List.mem_flatten.mpr ⟨term, member, inside⟩), c, pos, hit⟩

-- All bytes of the same character refer to the same span, even for a partial match.
theorem selected (atIndex : Nat → Option Span)
    (past : ∀ i j, i ≤ j → atIndex i = none → atIndex j = none)
    (valid : ∀ i s, atIndex i = some s → contains i s)
    (whole : ∀ i j s, atIndex i = some s → contains j s → atIndex j = some s)
    (indices : List Nat) (sorted : indices.Pairwise (· ≤ ·))
    (p : Nat) (s : Span) (here : atIndex p = some s) :
    covers p (scan atIndex indices []) ↔ ∃ i ∈ indices, contains i s := by
  rw [exact_bytes atIndex past p indices sorted]
  constructor
  · rintro (empty | ⟨i, member, t, hit, inside⟩)
    · simp [covers] at empty
    · have eq := whole i p t hit inside
      rw [here] at eq
      cases eq
      exact ⟨i, member, valid i s hit⟩
  · rintro ⟨i, member, inside⟩
    exact Or.inr ⟨i, member, s, whole p i s here inside, valid p s here⟩

end Fff.Highlights
