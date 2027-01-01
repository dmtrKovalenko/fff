import Std

namespace Fff.Fuzzy

abbrev Bytes := List UInt8
abbrev Pair := UInt8 × UInt8

def present (file : Bytes) (p : Pair) : Bool :=
  file.contains p.1 || file.contains p.2

def missing (file : Bytes) (ps : List Pair) :=
  ps.filter fun p => !present file p

def distinct (key : UInt8 → UInt8) (seen : Bytes) : List Pair → List Pair
  | [] => []
  | p :: ps =>
    if key p.1 ∈ seen then distinct key seen ps
    else p :: distinct key (key p.1 :: seen) ps

theorem subset (key : UInt8 → UInt8) (seen : Bytes) (ps : List Pair) :
    (distinct key seen ps).Sublist ps := by
  induction ps generalizing seen with
  | nil => exact .refl []
  | cons p ps ih =>
    rw [distinct]
    split
    · exact (ih seen).cons p
    · exact (ih _).cons₂ p

def covers (file a b : Bytes) : Prop :=
  (∀ x ∈ a, x ∈ file) ∨ (∀ y ∈ b, y ∈ file)

theorem variant (file a b : Bytes) (hit : covers file a b) :
    missing file (a.zip b) = [] := by
  apply List.filter_eq_nil_iff.mpr
  rintro ⟨x, y⟩ h
  obtain ⟨hx, hy⟩ := List.of_mem_zip h
  rcases hit with orig | alt
  · simp [present, orig x hx]
  · simp [present, alt y hy]

inductive Alignment (file : Bytes) : List Pair → Nat → Prop where
  | empty : Alignment file [] 0
  | hit (a b : Bytes) {ps cost} (h : covers file a b) (rest : Alignment file ps cost) :
    Alignment file (a.zip b ++ ps) cost
  | skip (a b : Bytes) {ps cost} (rest : Alignment file ps cost) :
    Alignment file (a.zip b ++ ps) (cost + a.length)

theorem losses {file ps cost} (h : Alignment file ps cost) :
    (missing file ps).length ≤ cost := by
  induction h with
  | empty => exact Nat.le_refl 0
  | hit a b inFile _ ih =>
    have m := variant file a b inFile
    simp only [missing, List.filter_append] at m ih ⊢
    simpa [m] using ih
  | skip a b _ ih =>
    have size := List.length_filter_le (fun p => !present file p) (a.zip b)
    rw [List.length_zip] at size
    simp only [missing, List.filter_append, List.length_append] at ih ⊢
    omega

theorem partition (file : Bytes) (ps : List Pair) :
    (missing file ps).length + (ps.filter (present file)).length = ps.length := by
  induction ps with
  | nil => rfl
  | cons p ps ih =>
    cases h : present file p <;> simp [missing, h] at ih ⊢ <;> omega

def scan (file : Bytes) (needed : Nat) : List Pair → Prop
  | [] => True
  | p :: ps =>
    if needed = 0 then True
    else if present file p then scan file (needed - 1) ps
    else needed ≤ ps.length ∧ scan file needed ps

theorem scan_count (file : Bytes) (needed : Nat) (ps : List Pair) (fits : needed ≤ ps.length) :
    scan file needed ps ↔ needed ≤ (ps.filter (present file)).length := by
  induction ps generalizing needed with
  | nil => simpa [scan] using fits
  | cons p ps ih =>
    rw [List.length_cons] at fits
    by_cases done : needed = 0
    · simp [scan, done]
    cases h : present file p with
    | true =>
      have next := ih (needed - 1) (by omega)
      simp [scan, done, h, next]
    | false =>
      by_cases room : needed ≤ ps.length
      · simp [scan, done, h, room, ih needed room]
      · have le := partition file ps
        simp [scan, done, h, room]
        omega

def passes (file : Bytes) (ps : List Pair) (typos : Nat) : Prop :=
  let needed := ps.length - typos
  scan file needed ps

theorem enough (file : Bytes) (ps : List Pair) (typos : Nat) :
    passes file ps typos ↔ (missing file ps).length ≤ typos := by
  have h := partition file ps
  unfold passes
  rw [scan_count _ _ _ (Nat.sub_le _ _)]
  omega

theorem next_miss (file : Bytes) (ps : List Pair) (typos : Nat) :
    passes file ps typos ↔ (missing file ps)[typos]? = none := by
  rw [enough, List.getElem?_eq_none_iff]

theorem retains {file ps cost} (h : Alignment file ps cost) (key : UInt8 → UInt8)
    (typos : Nat) (cap : cost ≤ typos) :
    passes file (distinct key [] ps) typos := by
  apply (enough _ _ _).mpr
  have sub := (subset key [] ps).filter (fun p => !present file p)
  exact Nat.le_trans sub.length_le (Nat.le_trans (losses h) cap)

def samePair (key p : Pair) : Bool :=
  p == key || p == key.swap

theorem required_byte {line ps cost} (aligned : Alignment line ps cost)
    (key : Pair) (typos : Nat) (cap : cost ≤ typos)
    (repeated : typos < (ps.filter (samePair key)).length) :
    present line key = true := by
  by_cases absent : present line key = true
  · exact absent
  have sub : (ps.filter (samePair key)).Sublist (missing line ps) := by
    have eq : (missing line ps).filter (samePair key) = ps.filter (samePair key) := by
      rw [missing, List.filter_filter]
      apply congrArg (fun pred => ps.filter pred)
      funext p
      by_cases h : samePair key p = true
      · simp only [h]
        simp [samePair] at h
        rcases h with rfl | rfl
        · simp [absent]
        · simpa [present, Bool.or_comm] using absent
      · simp [h]
    rw [← eq]
    exact List.filter_sublist
  have small := Nat.le_trans sub.length_le (Nat.le_trans (losses aligned) cap)
  omega

theorem line_length {hits line : Bytes} (size typos : Nat)
    (accepted : max (size - typos) 1 ≤ hits.length) (ordered : hits.Sublist line) :
    max (size - typos) 1 ≤ line.length := Nat.le_trans accepted ordered.length_le

-- The cursor stores one past the first occurrence, with zero reserved for the initial lookup.
def cursor (hit : Nat → Prop) (start next : Nat) : Prop :=
  ∃ pos, start ≤ pos ∧ next = pos + 1 ∧ hit pos ∧
    ∀ i, start ≤ i → hit i → pos ≤ i

theorem reuse {hit a start next} (first : cursor hit a next)
    (ordered : a ≤ start) (unused : start < next) :
    cursor hit start next := by
  obtain ⟨pos, _, hnext, found, earliest⟩ := first
  exact ⟨pos, by omega, hnext, found, fun i h => earliest i (Nat.le_trans ordered h)⟩

theorem inside {hit start next} (first : cursor hit start next) (len : Nat) :
    next ≤ start + len ↔ ∃ i, start ≤ i ∧ i < start + len ∧ hit i := by
  obtain ⟨pos, lower, hnext, found, earliest⟩ := first
  constructor
  · intro h
    exact ⟨pos, lower, by omega, found⟩
  · rintro ⟨i, left, right, yes⟩
    have := earliest i left yes
    omega

theorem finished {hit : Nat → Prop} {a start : Nat}
    (absent : ¬∃ i, a ≤ i ∧ hit i) (ordered : a ≤ start) (len : Nat) :
    ¬∃ i, start ≤ i ∧ i < start + len ∧ hit i := by
  rintro ⟨i, left, _, yes⟩
  exact absent ⟨i, Nat.le_trans ordered left, yes⟩

theorem span (hits size width : Nat) (pos : 0 < width) (cap : hits ≤ size)
    (density : 45 ≤ hits * 100 / width) : width ≤ size * 3 := by
  have h := (Nat.le_div_iff_mul_le pos).mp density
  omega

theorem density_test (hits size width cutoff : Nat) (pos : 0 < width)
    (cap : hits ≤ size) (low : 45 ≤ cutoff) :
    (width > size * 3 ∨ hits * 100 / width < cutoff) ↔ hits * 100 < cutoff * width := by
  rw [← Nat.div_lt_iff_lt_mul pos]
  constructor
  · rintro (tooWide | sparse)
    · apply Nat.lt_of_not_ge
      intro dense
      exact Nat.not_lt_of_le (span hits size width pos cap (Nat.le_trans low dense)) tooWide
    · exact sparse
  · exact Or.inr

theorem scaled_bounds (hits width cutoff : Nat) (limited : hits ≤ width)
    (fits : width ≤ 512) (level : cutoff ≤ 65) :
    hits * 100 ≤ 65535 ∧ cutoff * width ≤ 65535 := by
  have h := Nat.mul_le_mul level fits
  omega

end Fff.Fuzzy
