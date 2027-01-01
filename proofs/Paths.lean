import Std

namespace Fff.Paths

-- Lengths are measured in bytes after decoding the path.
theorem bounds (dir name capacity : Nat) (small : capacity ≤ 65536)
    (fits : dir + name < capacity) :
    let offset := (UInt16.ofNat dir).toNat
    let len := (UInt16.ofNat (dir + name)).toNat
    offset = dir ∧ len = dir + name ∧ offset ≤ min len capacity ∧ len + 1 ≤ capacity := by
  change dir % 65536 = dir ∧ (dir + name) % 65536 = dir + name ∧
    dir % 65536 ≤ min ((dir + name) % 65536) capacity ∧ (dir + name) % 65536 + 1 ≤ capacity
  omega

def chunks (n : Nat) := (n + 15) / 16

theorem filename (dir name : Nat) (present : 0 < name) :
    let count := chunks (dir + name) - dir / 16
    0 < count ∧ dir % 16 + name ≤ count * 16 := by
  unfold chunks
  dsimp
  omega

-- Parent indices can only be reused up to the last complete chunk.
theorem share (parent name : List UInt8) :
    let boundary := parent.length / 16 * 16
    parent.take boundary ++ (parent ++ name).drop boundary = parent ++ name := by
  dsimp
  rw [← List.take_append_of_le_length (l₂ := name) (by omega)]
  exact List.take_append_drop _ _

-- Selecting the covering chunks and trimming both ends recovers the requested bytes.
theorem extract (data : List UInt8) (start len : Nat) :
    let selected := (data.take (chunks (start + len) * 16)).drop (start / 16 * 16)
    (selected.drop (start % 16)).take len = (data.drop start).take len := by
  dsimp
  rw [List.drop_drop, show start / 16 * 16 + start % 16 = start by omega,
      List.drop_take, List.take_take, Nat.min_eq_left (by unfold chunks; omega)]

def lastWidth (n : Nat) := if n % 16 = 0 then 16 else n % 16

theorem last_chunk (n : Nat) (positive : 0 < n) :
    0 < lastWidth n ∧ lastWidth n ≤ 16 ∧ (chunks n - 1) * 16 + lastWidth n = n := by
  unfold lastWidth chunks
  split <;> omega

theorem suffix (front tail padding : List UInt8) (positive : 0 < tail.length)
    (fits : tail.length ≤ 16) (complete : front.length % 16 = 0) :
    let used := lastWidth (front.length + tail.length)
    ((tail ++ padding).take used).reverse ++ front.reverse = (front ++ tail).reverse := by
  have size : lastWidth (front.length + tail.length) = tail.length := by
    unfold lastWidth
    split <;> omega
  dsimp
  rw [size]
  simp

open List in
-- The directory prefix always ends with a separator, and a file name contains none.
theorem parent_prefix (p dir name : List UInt8) (plain : 47 ∉ name) :
    (p ++ [47]) <+: (dir ++ name) ↔ (p ++ [47]) <+: dir := by
  constructor
  · induction dir generalizing p with
    | nil =>
      intro h
      exact (plain (h.mem (by simp))).elim
    | cons d ds ih =>
      cases p with
      | nil => simp [List.cons_prefix_cons]
      | cons a ps =>
        simp only [List.cons_append, List.cons_prefix_cons]
        exact fun h => ⟨h.1, ih ps h.2⟩
  · intro h
    exact h.trans (List.prefix_append _ _)

open List in
theorem lower_bound (p entry : List UInt8) (h : p <+: entry) : p ≤ entry := by
  letI : Std.Irrefl (fun a b : UInt8 => a < b) := ⟨UInt8.lt_irrefl⟩
  exact h.le

-- Once a sorted scan at the lower bound encounters a nonmatch, no later entry matches.
open List in
theorem in_range (p current later : List UInt8)
    (lo : p ≤ current) (hi : current ≤ later) (found : p <+: later) :
    p <+: current := by
  induction p generalizing current later with
  | nil => exact List.nil_prefix
  | cons a ps ih =>
    cases current with
    | nil => simp at lo
    | cons b rest =>
      cases later with
      | nil => simp at found
      | cons c tail =>
        rw [List.cons_prefix_cons] at found ⊢
        rw [← List.not_lt, List.cons_lt_cons_iff] at lo hi
        obtain ⟨same, sub⟩ := found
        subst c
        have he := UInt8.le_antisymm (UInt8.not_lt.mp (fun h => lo (.inl h)))
          (UInt8.not_lt.mp (fun h => hi (.inl h)))
        subst b
        refine ⟨rfl, ih rest tail ?_ ?_ sub⟩
        · exact List.not_lt.mp fun h => lo (.inr ⟨rfl, h⟩)
        · exact List.not_lt.mp fun h => hi (.inr ⟨rfl, h⟩)

-- A directory keeps its byte path and its live bit even when other slots are deleted.
abbrev Directory := List UInt8 × Bool

def live (rows : List Directory) := rows.countP Prod.snd

def hits (prefixes : List (List UInt8)) (path : List UInt8) :=
  prefixes.any fun p => p.isPrefixOf path

def mark (prefixes : List (List UInt8)) (rows : List Directory) :=
  rows.map fun d => (d.1, d.2 && !hits prefixes d.1)

def changed (prefixes : List (List UInt8)) (rows : List Directory) :=
  rows.countP fun d => d.2 && hits prefixes d.1

theorem conservation (ps : List (List UInt8)) (rows : List Directory) :
    live (mark ps rows) + changed ps rows = live rows := by
  induction rows with
  | nil => rfl
  | cons d ds ih =>
    simp only [live, mark, changed, List.map_cons, List.countP_cons] at *
    cases d.2 <;> cases hits ps d.1 <;> simp at * <;> omega

-- The sorted base visits overlapping prefixes separately. The overlay checks their union once.
def byPrefix : List (List UInt8) → List Directory → List Directory × Nat
  | [], rows => (rows, 0)
  | p :: ps, rows =>
    let rest := byPrefix ps (mark [p] rows)
    (rest.1, changed [p] rows + rest.2)

theorem grouping (ps : List (List UInt8)) (rows : List Directory) :
    byPrefix ps rows = (mark ps rows, changed ps rows) := by
  induction ps generalizing rows with
  | nil =>
    simp [byPrefix, mark, changed, hits]
  | cons p ps ih =>
    have same : mark ps (mark [p] rows) = mark (p :: ps) rows := by
      simp only [mark, List.map_map]
      apply List.map_congr_left
      intro d _
      simp [Function.comp, hits, Bool.not_or, Bool.and_assoc]
    rw [byPrefix, ih, same]
    have h₁ := conservation [p] rows
    have h₂ := conservation ps (mark [p] rows)
    rw [same] at h₂
    have h₃ := conservation (p :: ps) rows
    congr 1
    omega

theorem live_total (ps : List (List UInt8)) (base overlay : List Directory) :
    let before := live (base ++ overlay)
    let removed := (byPrefix ps base).2 + changed ps overlay
    removed ≤ before ∧ before - removed = live (mark ps (base ++ overlay)) := by
  rw [grouping]
  have h := conservation ps (base ++ overlay)
  simp only [changed, List.countP_append] at *
  omega

theorem repeated (ps : List (List UInt8)) (rows : List Directory) :
    changed ps (mark ps rows) = 0 := by
  have same : mark ps (mark ps rows) = mark ps rows := by
    simp only [mark, List.map_map]
    apply List.map_congr_left
    intro d _
    simp [Function.comp]
  have h := conservation ps (mark ps rows)
  rw [same] at h
  omega

open List in
theorem skip_scan (ps : List (List UInt8)) (base overlay : List Directory)
    (dir name p : List UInt8) (visible : (dir, true) ∈ base ++ overlay)
    (plain : 47 ∉ name) (selected : p ++ [47] ∈ ps)
    (none : (byPrefix ps base).2 + changed ps overlay = 0) :
    ¬ (p ++ [47]) <+: (dir ++ name) := by
  intro h
  have hit : hits ps dir = true :=
    List.any_eq_true.mpr ⟨_, selected, List.isPrefixOf_iff_prefix.mpr
      ((parent_prefix p dir name plain).mp h)⟩
  rw [grouping] at none
  have total : changed ps (base ++ overlay) = 0 := by
    rw [changed, List.countP_append]
    exact none
  exact List.countP_eq_zero.mp total _ visible (by simp [hit])

end Fff.Paths
