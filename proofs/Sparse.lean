import Std

namespace Fff.Sparse

-- The low seven bits carry data. Bit seven signals that more digits follow.
def emit (n : Nat) : List Nat :=
  if n < 128 then [n] else (128 + n % 128) :: emit (n / 128)
termination_by n
decreasing_by omega

def read (p gap scale : Nat) : List Nat → List Nat
  | [] => []
  | byte :: rest =>
    if byte < 128 then
      let q := p + gap + scale * byte
      q :: read q 0 1 rest
    else read p (gap + scale * (byte % 128)) (scale * 128) rest

theorem gap_roundtrip (n p gap scale : Nat) (tail : List Nat) :
    read p gap scale (emit n ++ tail) =
      (p + gap + scale * n) :: read (p + gap + scale * n) 0 1 tail := by
  induction n using Nat.strongRecOn generalizing gap scale with
  | ind n ih =>
    rw [emit]
    split
    · next h => simp [read, h]
    · next h =>
      have bound : ¬ 128 + n % 128 < 128 := by omega
      rw [List.cons_append, read, if_neg bound, ih _ (by omega)]
      have digit : (128 + n % 128) % 128 = n % 128 := by omega
      have rebuild :
          p + (gap + scale * (n % 128)) + scale * 128 * (n / 128) =
            p + gap + scale * n := by
        rw [Nat.mul_assoc, ← Nat.add_assoc p gap, Nat.add_assoc (p + gap),
            ← Nat.mul_add, Nat.mod_add_div]
      rw [digit, rebuild]

def encode (prev : Nat) : List Nat → List Nat
  | [] => []
  | pos :: rest => emit (pos - prev) ++ encode pos rest

def sorted (prev : Nat) : List Nat → Prop
  | [] => True
  | pos :: rest => prev ≤ pos ∧ sorted pos rest

-- Set positions arrive in ascending order, including position zero.
theorem positions (xs : List Nat) (prev : Nat) (order : sorted prev xs) :
    read prev 0 1 (encode prev xs) = xs := by
  induction xs generalizing prev with
  | nil => rfl
  | cons x xs ih =>
    obtain ⟨le, next⟩ := order
    rw [encode, gap_roundtrip, Nat.add_zero, Nat.one_mul, Nat.add_sub_of_le le, ih x next]

theorem lower {xs : List Nat} {prev bit : Nat} (order : sorted prev xs)
    (hit : bit ∈ xs) : prev ≤ bit := by
  induction xs generalizing prev with
  | nil => simp at hit
  | cons x xs ih =>
    obtain ⟨le, rest⟩ := order
    rcases List.mem_cons.mp hit with h | h
    · omega
    · exact Nat.le_trans le (ih rest h)

-- Track one bit of the accumulated mask, flushing the current word and
-- clearing skipped words whenever a posting moves into the next word.
def keeps (bit word : Nat) (mask : Prop) : List Nat → Prop
  | [] => bit / 64 = word ∧ mask
  | x :: rest =>
    if x / 64 = word then keeps bit word (mask ∨ bit % 64 = x % 64) rest
    else if bit / 64 < x / 64 then bit / 64 = word ∧ mask
    else keeps bit (x / 64) (bit % 64 = x % 64) rest

theorem merge (xs : List Nat) (prev bit : Nat) (mask : Prop) (order : sorted prev xs) :
    keeps bit (prev / 64) mask xs ↔ (bit / 64 = prev / 64 ∧ mask) ∨ bit ∈ xs := by
  induction xs generalizing prev mask with
  | nil => simp [keeps]
  | cons x xs ih =>
    obtain ⟨le, rest⟩ := order
    have index : (bit / 64 = x / 64 ∧ bit % 64 = x % 64) ↔ bit = x := by omega
    rw [keeps, List.mem_cons]
    split
    · next same =>
      rw [← same, ih x _ rest, and_or_left, index, or_assoc]
    · next change =>
      split
      · next past =>
        have ne : bit ≠ x := by omega
        have absent : bit ∉ xs := fun h => by have := lower rest h; omega
        simp [absent, ne]
      · next pending =>
        have other : bit / 64 ≠ prev / 64 := by omega
        rw [ih x _ rest, index]
        simp [other]

theorem intersection (xs : List Nat) (bit : Nat) (candidate : Prop) (order : sorted 0 xs) :
    (candidate ∧ keeps bit 0 False (read 0 0 1 (encode 0 xs))) ↔
      candidate ∧ bit ∈ xs := by
  rw [positions xs 0 order]
  exact and_congr_right fun _ => by simpa using merge xs 0 bit False order

def offset (n : Nat) : Nat := (UInt32.ofNat n).toNat

theorem offset_limit (n : Nat) : n ≤ 4294967295 ↔ offset n = n := by
  change n ≤ 4294967295 ↔ n % 4294967296 = n
  omega

-- The two stored offsets delimit exactly one column, even at the end of the buffer.
theorem column_bytes (before column after : List UInt8)
    (fits : (before ++ column ++ after).length ≤ 4294967295) :
    let start := offset before.length
    let stop := offset (before ++ column).length
    ((before ++ column ++ after).drop start).take (stop - start) = column := by
  simp only [List.length_append] at fits
  dsimp
  rw [(offset_limit before.length).mp (by omega),
      (offset_limit (before ++ column).length).mp (by simp only [List.length_append]; omega)]
  simp [List.append_assoc]

example : encode 0 [0, 63, 64, 192, 16576] = [0, 63, 1, 128, 1, 128, 128, 1] := by
  simp [encode, emit]

end Fff.Sparse
