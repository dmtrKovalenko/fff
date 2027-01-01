import Std

namespace Fff.Bigrams

local notation "Byte" => BitVec 8

-- A row has two 64-bit words. The byte table and the bitmap use the same bit.
theorem address (a b : Nat) (ha : 32 ≤ a) (hb : 32 ≤ b) (ea : a ≤ 126) (eb : b ≤ 126) :
    (2 * a + b / 64) * 64 + b % 64 = 128 * a + b ∧
    32 * 128 ≤ 128 * a + b ∧ 128 * a + b < 128 * 128 ∧
    ((2 * a + b / 64) % 2 = 0 → b % 64 ≠ 0) := by
  omega

def slot (a b : Nat) := (a - 32) * 95 + (b - 32)

theorem compact (a b : Nat) (ha : 32 ≤ a) (hb : 32 ≤ b) (ea : a ≤ 126) (eb : b ≤ 126) :
    slot a b < 95 * 95 ∧ slot a b / 95 + 32 = a ∧ slot a b % 95 + 32 = b := by
  unfold slot
  omega

-- One mark per little-endian byte. The release uses wrapping multiplication.
def spread (bits : Byte) : BitVec 64 :=
  let b := bits.zeroExtend 64
  (b &&& 1) ||| ((b &&& 2) <<< 7) ||| ((b &&& 4) <<< 14) ||| ((b &&& 8) <<< 21) |||
  ((b &&& 16) <<< 28) ||| ((b &&& 32) <<< 35) ||| ((b &&& 64) <<< 42) |||
  ((b &&& 128) <<< 49)

theorem pack : ∀ b : Byte, (spread b * 0x0102040810204080) >>> 56 = b.zeroExtend 64 := by
  decide

def lower (b : Byte) := if 65 ≤ b ∧ b ≤ 90 then b ||| 32 else b
def normalize (b : Byte) := if 32 ≤ b ∧ b ≤ 126 then lower b else 0

theorem normal : ∀ b : Byte, normalize (lower b) = normalize b := by decide

-- Both the seven-bit pair and the one-bit word selector have disjoint fields.
theorem join (hi lo width : Nat) (fit : lo < 2 ^ width) :
    (hi <<< width ||| lo) = 2 ^ width * hi + lo ∧
    (hi <<< width ^^^ lo) = 2 ^ width * hi + lo := by
  constructor <;> apply Nat.eq_of_testBit_eq <;> intro i <;>
    simp only [Nat.testBit_or, Nat.testBit_xor, Nat.testBit_shiftLeft,
      Nat.testBit_two_pow_mul_add hi fit]
  all_goals
    by_cases small : i < width
    · simp [small, Nat.not_le.mpr small]
    · have high := Nat.le_of_not_lt small
      have zero := Nat.testBit_lt_two_pow (Nat.lt_of_lt_of_le fit (Nat.pow_le_pow_right (by decide) high))
      simp [small, high, zero]

theorem printable : ∀ b : Byte, normalize b ≠ 0 ↔ 32 ≤ b ∧ b ≤ 126 := by decide

-- Packing drops the zero row and the zero column. No other normalized key is lost.
theorem kept (a b : Byte) :
    let x := (normalize a).toNat
    let y := (normalize b).toNat
    let pos := (x <<< 7) ||| y
    pos < 16384 ∧
    (64 ≤ pos / 64 ∧ ¬(pos / 64 % 2 = 0 ∧ pos % 64 = 0) ↔
      normalize a ≠ 0 ∧ normalize b ≠ 0) := by
  have bound : ∀ c : Byte, (normalize c).toNat = 0 ∨
      32 ≤ (normalize c).toNat ∧ (normalize c).toNat < 127 := by decide
  have ha := bound a
  have hb := bound b
  have zero (p : Nat) : (p / 64 % 2 = 0 ∧ p % 64 = 0) ↔ p % (64 * 2) = 0 := by
    rw [Nat.mod_mul]
    omega
  dsimp
  rw [(join _ _ 7 (by omega)).1, zero]
  have mod (x y : Nat) (h : y < 128) : (2 ^ 7 * x + y) % (64 * 2) = y := by
    change (128 * x + y) % 128 = y
    rw [Nat.mul_add_mod, Nat.mod_eq_of_lt h]
  rw [mod _ _ (by omega)]
  simp only [← BitVec.toNat_inj, BitVec.toNat_zero]
  omega

-- The products in the density test fit even for the widest usize and u32.
theorem fits (n factor : Nat) (hn : n < 2 ^ 64) (hf : factor < 2 ^ 32) :
    n * factor < 2 ^ 128 :=
  Nat.lt_of_le_of_lt (Nat.mul_le_mul (Nat.le_of_lt hn) (Nat.le_of_lt hf)) (by decide)

theorem density (count total minimum : Nat) (positive : 0 < total) :
    (total * minimum ≤ count * 100 ∧ count * 100 < total * 90) ↔
    (minimum ≤ count * 100 / total ∧ count * 100 / total < 90) := by
  rw [Nat.le_div_iff_mul_le positive, Nat.div_lt_iff_lt_mul positive,
    Nat.mul_comm total minimum, Nat.mul_comm total 90]

abbrev Text := Nat → Byte
abbrev Key := Byte × Byte

def occurs (text : Text) (len stride : Nat) (key : Key) : Prop :=
  key.1 ≠ 0 ∧ key.2 ≠ 0 ∧ ∃ i, i + stride < len ∧
    (normalize (text i), normalize (text (i + stride))) = key

-- Setting stride to 1 gives adjacent pairs, 2 gives pairs with a skipped byte.
theorem mandatory {file query : Text} {start n m stride key}
    (size : start + m ≤ n)
    (hit : ∀ i, i < m → lower (file (start + i)) = lower (query i))
    (need : occurs query m stride key) :
    occurs file n stride key := by
  obtain ⟨ha, hb, i, hi, pair⟩ := need
  refine ⟨ha, hb, start + i, by omega, ?_⟩
  have same (j) (hj : j < m) : normalize (file (start + j)) = normalize (query j) := by
    rw [← normal, hit j hj, normal]
  rw [Nat.add_assoc, same i (by omega), same _ hi, pair]

-- All retained columns must contain the file. Unindexed files are admitted separately.
def passes (query : Text) (m : Nat) (incomplete : Prop)
    (tracked posted : Nat → Key → Prop) : Prop :=
  incomplete ∨ ∀ d, (d = 1 ∨ d = 2) → ∀ k, tracked d k → occurs query m d k → posted d k

theorem candidate {file query : Text} {start n m} {incomplete : Prop}
    {tracked posted : Nat → Key → Prop}
    (size : start + m ≤ n)
    (hit : ∀ i, i < m → lower (file (start + i)) = lower (query i))
    (index : ¬incomplete → ∀ d, (d = 1 ∨ d = 2) → ∀ k, tracked d k → occurs file n d k → posted d k) :
    passes query m incomplete tracked posted := by
  by_cases unknown : incomplete
  · exact Or.inl unknown
  · exact Or.inr fun d hd k hk need => index unknown d hd k hk (mandatory size hit need)

theorem tail_mask {i n : Nat} (valid : i < n) :
    i / 64 < (n + 63) / 64 ∧
    (i / 64 + 1 = (n + 63) / 64 → n % 64 ≠ 0 → i % 64 < n % 64) := by
  omega

end Fff.Bigrams
