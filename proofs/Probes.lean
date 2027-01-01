import Std

namespace Fff.Probes

abbrev Word := BitVec 64

structure Masks where
  zero : Word
  one : Word
  two : Word

def initial : Masks := ⟨.allOnes 64, .allOnes 64, .allOnes 64⟩

def step (s : Masks) (bits : Word) : Masks :=
  ⟨s.zero &&& bits, (s.one &&& bits) ||| s.zero, (s.two &&& bits) ||| s.one⟩

def counted (s : Masks) (i n : Nat) : Prop :=
  (s.zero.getLsbD i = true ↔ n = 0) ∧
  (s.one.getLsbD i = true ↔ n ≤ 1) ∧
  (s.two.getLsbD i = true ↔ n ≤ 2)

theorem advance (s : Masks) (bits : Word) (i n : Nat) (h : counted s i n) :
    counted (step s bits) i (n + if bits.getLsbD i then 0 else 1) := by
  obtain ⟨a, b, c⟩ := h
  cases hb : bits.getLsbD i <;> simp [step, counted, hb, a, b, c] <;> omega

def misses (columns : List Word) (i : Nat) :=
  (columns.filter fun w => !w.getLsbD i).length

theorem accumulate (columns : List Word) (s : Masks) (i n : Nat) (h : counted s i n) :
    counted (columns.foldl step s) i (n + misses columns i) := by
  induction columns generalizing s n with
  | nil => simpa [misses] using h
  | cons w ws ih =>
    have next := ih _ _ (advance s w i n h)
    rw [List.foldl_cons]
    cases hb : w.getLsbD i <;>
      simpa [misses, hb, Nat.add_assoc, Nat.add_comm 1] using next

theorem exact_masks (columns : List Word) (i : Nat) (hi : i < 64) :
    counted (columns.foldl step initial) i (misses columns i) := by
  have h : counted initial i 0 := by
    simp only [counted, initial, BitVec.getLsbD_allOnes, hi]
    simp
  simpa using accumulate columns _ i 0 h

-- An untracked probe cannot count as a miss.
theorem untracked (xs : List (Option Word)) (i : Nat) (hi : i < 64) :
    counted ((xs.filterMap id).foldl step initial) i
      (misses (xs.map (fun x => x.getD (.allOnes 64))) i) := by
  have h : misses (xs.map (fun x => x.getD (.allOnes 64))) i =
      misses (xs.filterMap id) i := by
    induction xs with
    | nil => rfl
    | cons x xs ih =>
      unfold misses at *
      cases x <;> simp only [List.map_cons, List.filterMap_cons, id_eq,
          Option.getD_none, Option.getD_some, List.filter_cons, BitVec.getLsbD_allOnes, hi] <;> split <;> simp_all
  rw [h]
  exact exact_masks _ i hi

theorem no_filter (columns : List Word) (i k : Nat) (few : columns.length ≤ k) :
    misses columns i ≤ k :=
  Nat.le_trans (List.length_filter_le _ _) few

theorem start (w : Word) :
    step initial w = ⟨w, .allOnes 64, .allOnes 64⟩ := by
  simp [step, initial]
  bv_decide

theorem from_first (w : Word) (xs : List Word) (i : Nat) (hi : i < 64) :
    counted (xs.foldl step ⟨w, .allOnes 64, .allOnes 64⟩) i (misses (w :: xs) i) := by
  rw [← start, ← List.foldl_cons]
  exact exact_masks _ i hi

-- With one required hit the fast path unions all known columns.
theorem one_hit (w : Word) (xs : List Word) (i : Nat) (hi : i < 64) :
    (xs.foldl (· ||| ·) w).getLsbD i = true ↔ misses (w :: xs) i ≤ xs.length := by
  induction xs generalizing w with
  | nil =>
    cases h : w.getLsbD i <;> simp [misses, h]
  | cons x xs ih =>
    rw [List.foldl_cons, ih]
    have h := no_filter xs i xs.length (Nat.le_refl _)
    unfold misses at *
    cases hw : w.getLsbD i <;> cases hx : x.getLsbD i <;>
      simp only [BitVec.getLsbD_or, hw, hx, List.filter_cons, List.length_cons] <;>
      simp_all <;> omega

-- Rust pops the last column before folding the remaining columns in forward order.
theorem from_last (w : Word) (xs : List Word) (i : Nat) (hi : i < 64) :
    counted (xs.foldl step ⟨w, .allOnes 64, .allOnes 64⟩) i (misses (xs ++ [w]) i) := by
  have perm : misses (xs ++ [w]) i = misses (w :: xs) i := by
    unfold misses
    cases h : w.getLsbD i <;> simp [h, List.filter_append]
  rw [perm]
  exact from_first w xs i hi

-- Every offset is present in its chunk, including a partial final chunk.
theorem chunk_index (i n : Nat) (hi : i < n) :
    let block := i / 32
    let lane := i % 32
    block * 32 + lane = i ∧ lane < min 32 (n - block * 32) := by
  dsimp
  omega

-- With more than one required hit, the selected mask must be either one or two.
theorem allowed (bytes keys tracked : Nat) (pairs : keys + 1 ≤ bytes)
    (probed : tracked ≤ min (keys - 1) 6 + 1) :
    let k := min (min (bytes / 3) 2) (min (keys - 1) 6)
    k + 1 < tracked → k = 1 ∨ k = 2 := by
  dsimp
  omega

theorem positions (keys i : Nat) (inRange : i < min keys 7) :
    let intervals := min (keys - 1) 6
    let pos := i * (keys - 1) / max 1 intervals
    intervals + 1 = min keys 7 ∧ pos < keys ∧
      pos = if keys ≤ 7 then i else i * (keys - 1) / 6 := by
  dsimp only
  refine ⟨by omega, ?_⟩
  split
  · by_cases one : keys = 1
    · subst keys
      have : i = 0 := by omega
      subst i
      decide
    have h : max 1 (min (keys - 1) 6) = keys - 1 := by omega
    rw [h, Nat.mul_div_cancel _ (by omega : 0 < keys - 1)]
    omega
  · have h : max 1 (min (keys - 1) 6) = 6 := by omega
    have le := Nat.mul_le_mul_right (keys - 1) (by omega : i ≤ 6)
    rw [h]
    omega

-- The original query accepted any combination of k probes, keeping duplicate positions.
def choose (i : Nat) : Nat → List Word → Prop
  | 0, _ => True
  | _ + 1, [] => False
  | n + 1, w :: ws =>
    (w.getLsbD i = true ∧ choose i n ws) ∨ choose i (n + 1) ws

theorem choose_count (ws : List Word) (i k : Nat) :
    choose i k ws ↔ k + misses ws i ≤ ws.length := by
  induction ws generalizing k with
  | nil => cases k <;> simp [choose, misses]
  | cons w ws ih =>
    cases k with
    | zero => simpa [choose] using no_filter (w :: ws) i _ (Nat.le_refl _)
    | succ n =>
      rw [choose, ih, ih]
      cases h : w.getLsbD i <;> simp [misses, h] <;> omega

def accept (s : Masks) (i k : Nat) : Prop :=
  if k = 0 then s.zero.getLsbD i = true
  else if k = 1 then s.one.getLsbD i = true
  else s.two.getLsbD i = true

theorem budget (s : Masks) (i n k : Nat) (h : counted s i n) (bound : k ≤ 2) :
    accept s i k ↔ n ≤ k := by
  obtain ⟨a, b, c⟩ := h
  simp only [accept, a, b, c]
  split
  · omega
  · split <;> omega

-- Even when the typo budget covers all probes, the old query required one hit if possible.
theorem combinations (xs : List (Option Word)) (i bytes : Nat) (hi : i < 64) :
    let typos := min (bytes / 3) 2
    let required := if xs.length ≤ typos then min 1 xs.length else xs.length - typos
    choose i required (xs.map fun x => x.getD (.allOnes 64)) ↔
      accept ((xs.filterMap id).foldl step initial) i (min typos (xs.length - 1)) := by
  dsimp only
  rw [choose_count, List.length_map, budget _ _ _ _ (untracked xs i hi) (by omega)]
  split <;> omega

end Fff.Probes
