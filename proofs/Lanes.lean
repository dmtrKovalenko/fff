import Std

namespace Fff.Lanes

local notation "Byte" => BitVec 8

def lower (b : Byte) := if 65 ≤ b ∧ b ≤ 90 then b ||| 32 else b
def upper (b : Byte) := if 97 ≤ b ∧ b ≤ 122 then b ^^^ 32 else b

theorem folded (x y : Byte) (normalized : lower y = y) :
    (x ||| (y ^^^ upper y)) = y ↔ lower x = y := by
  constructor
  · intro h
    unfold upper at h
    split at h
    · next hy =>
        have char : ∀ b : Byte, 97 ≤ (b ||| 32) → (b ||| 32) ≤ 122 →
            lower b = (b ||| 32) := by decide
        simp [← BitVec.xor_assoc] at h
        rw [← h] at hy ⊢
        exact char x hy.1 hy.2
    · simp at h
      exact h ▸ normalized
  · rintro rfl
    have self : ∀ b : Byte, (b ||| (lower b ^^^ upper (lower b))) = lower b := by decide
    exact self x

theorem scalar (x y : Byte) (normalized : lower y = y) :
    x = y ∨ (97 ≤ y ∧ y ≤ 122 ∧ x = y ^^^ 32) ↔ lower x = y := by
  constructor
  · rintro (rfl | ⟨lo, hi, rfl⟩)
    · exact normalized
    · have toggle : ∀ b : Byte, 97 ≤ b → b ≤ 122 → lower (b ^^^ 32) = b := by decide
      exact toggle y lo hi
  · rintro rfl
    have either : ∀ b : Byte, b = lower b ∨
        (97 ≤ lower b ∧ lower b ≤ 122 ∧ b = lower b ^^^ 32) := by decide
    exact either x

-- A complete match passes both SIMD comparisons and the scalar tail test.
theorem filters (hay needle : Nat → Byte) (pos len a b : Nat)
    (ha : a < len) (hb : b < len)
    (hit : ∀ i < len, lower (hay (pos + i)) = needle i) :
    ((hay (pos + a) ||| (needle a ^^^ upper (needle a))) = needle a ∧
     (hay (pos + b) ||| (needle b ^^^ upper (needle b))) = needle b) ∧
    (hay (pos + a) = needle a ∨
      (97 ≤ needle a ∧ needle a ≤ 122 ∧ hay (pos + a) = needle a ^^^ 32)) := by
  have normalized (i) (h : i < len) : lower (needle i) = needle i := by
    rw [← hit i h]
    have idem : ∀ x : Byte, lower (lower x) = lower x := by decide
    apply idem
  exact ⟨⟨(folded _ _ (normalized a ha)).mpr (hit a ha),
          (folded _ _ (normalized b hb)).mpr (hit b hb)⟩,
         (scalar _ _ (normalized a ha)).mpr (hit a ha)⟩

-- Each selected needle byte gets a slice of exactly the same length.
theorem starts (bytes len offset pos : Nat) (fits : len ≤ bytes) (inside : offset < len) :
    offset + (bytes - len + 1) ≤ bytes ∧
    (pos < bytes - len + 1 ↔ pos + len ≤ bytes) := by
  omega

-- The extra block, when present, ends exactly where the scalar scan starts.
theorem groups (count n : Nat) (width : n = 16 ∨ n = 32) :
    let paired := count / n / 2 * (2 * n)
    let tail := count - count % n
    (paired = tail ∨ paired + n = tail) ∧ tail ≤ count ∧ count < tail + n := by
  rcases width with rfl | rfl <;> dsimp <;> omega

-- Two complete masks occupy adjacent, nonoverlapping halves of a u64.
def pair {n : Nat} (a b : BitVec n) : BitVec 64 :=
  a.setWidth 64 ||| (b.setWidth 64 <<< n)

theorem packed {n : Nat} (a b : BitVec n) (fit : 2 * n ≤ 64) (i : Nat) :
    let lane := if i < n then a.getLsbD i else b.getLsbD (i - n)
    (pair a b).getLsbD i = lane ∧
      (a.setWidth 64 ^^^ (b.setWidth 64 <<< n)).getLsbD i = lane := by
  simp only [pair, BitVec.getLsbD_or, BitVec.getLsbD_xor, BitVec.getLsbD_shiftLeft,
    BitVec.getLsbD_setWidth]
  split
  · next hi => simp [hi, show i < 64 by omega]
  · next hi =>
      have zero := BitVec.getLsbD_of_ge a i (by omega)
      by_cases small : i < 64
      · simp [zero, hi, small, show i - n < 64 by omega]
      · simp [zero, small, BitVec.getLsbD_of_ge b (i - n) (by omega)]

-- The verifier only subtracts from nonzero masks, so Nat subtraction is exact.
def clear (bits : Nat) := bits &&& (bits - 1)

theorem remaining (bits i : Nat) :
    (clear bits).testBit i = true ↔
    bits.testBit i = true ∧ ∃ j < i, bits.testBit j = true := by
  induction i generalizing bits with
  | zero =>
    simp [clear]
    omega
  | succ i ih =>
    simp only [clear, Nat.testBit_and, Bool.and_eq_true] at ih ⊢
    simp only [Nat.testBit_succ]
    rcases Nat.mod_two_eq_zero_or_one bits with even | odd
    · rw [show (bits - 1) / 2 = bits / 2 - 1 by omega, ih]
      apply and_congr_right
      intro _
      constructor
      · rintro ⟨j, hj, h⟩
        exact ⟨j + 1, by omega, by rwa [Nat.testBit_succ]⟩
      · rintro ⟨_ | j, hj, h⟩
        · simp [even] at h
        · exact ⟨j, by omega, by rwa [← Nat.testBit_succ]⟩
    · rw [show (bits - 1) / 2 = bits / 2 by omega]
      exact ⟨fun h => ⟨h.1, 0, by omega, by simp [odd]⟩, fun h => ⟨h.1, h.1⟩⟩

-- The first set bit is the index returned by trailing_zeros.
theorem clear_first {bits first : Nat} (hit : bits.testBit first = true)
    (least : ∀ i, bits.testBit i = true → first ≤ i) (i : Nat) :
    (clear bits).testBit i = true ↔ bits.testBit i = true ∧ first < i := by
  rw [remaining]
  exact ⟨fun ⟨h, j, hj, hj'⟩ => ⟨h, Nat.lt_of_le_of_lt (least j hj') hj⟩,
         fun ⟨h, hi⟩ => ⟨h, first, hi, hit⟩⟩

-- A set bit can be a false positive. Only full comparisons can accept it.
inductive Verify (exactHit : Nat → Prop) : Nat → Option Nat → Prop where
  | empty : Verify exactHit 0 none
  | accept {bits i : Nat} (hit : bits.testBit i = true)
      (least : ∀ j, bits.testBit j = true → i ≤ j)
      (ok : exactHit i) : Verify exactHit bits (some i)
  | reject {bits i : Nat} {result} (hit : bits.testBit i = true)
      (least : ∀ j, bits.testBit j = true → i ≤ j)
      (miss : ¬ exactHit i) (rest : Verify exactHit (clear bits) result) :
      Verify exactHit bits result

-- A nonempty mask has a first set bit, and each rejection decreases the mask.
theorem terminates (exactHit : Nat → Prop) (bits : Nat) : ∃ result, Verify exactHit bits result := by
  classical
  induction bits using Nat.strongRecOn with
  | ind bits ih =>
    by_cases zero : bits = 0
    · subst bits
      exact ⟨none, .empty⟩
    have someBit : ∃ i, bits.testBit i = true := by
      apply Classical.byContradiction
      intro h
      apply zero
      apply Nat.eq_of_testBit_eq
      intro i
      simp [show bits.testBit i ≠ true from fun hi => h ⟨i, hi⟩]
    have first : ∃ i, bits.testBit i = true ∧ ∀ j, bits.testBit j = true → i ≤ j := by
      obtain ⟨i, hit⟩ := someBit
      induction i using Nat.strongRecOn with
      | ind i earlier =>
        by_cases prev : ∃ j < i, bits.testBit j = true
        · obtain ⟨j, lt, hj⟩ := prev
          exact earlier j lt hj
        · exact ⟨i, hit, fun j hj => Nat.le_of_not_gt fun lt => prev ⟨j, lt, hj⟩⟩
    obtain ⟨i, hit, least⟩ := first
    by_cases ok : exactHit i
    · exact ⟨some i, .accept hit least ok⟩
    · have lt : clear bits < bits :=
        Nat.lt_of_le_of_lt Nat.and_le_right (Nat.sub_lt (by omega) (by decide))
      obtain ⟨result, trace⟩ := ih _ lt
      exact ⟨result, .reject hit least ok trace⟩

theorem leftmost {exactHit bits result} (trace : Verify exactHit bits result) :
    match result with
    | none => ∀ j, bits.testBit j = true → ¬ exactHit j
    | some i => bits.testBit i = true ∧ exactHit i ∧
        ∀ j, bits.testBit j = true → exactHit j → i ≤ j := by
  induction trace with
  | empty => simp
  | accept hit least ok => exact ⟨hit, ok, fun j h _ => least j h⟩
  | @reject bits i result hit least miss _ ih =>
    have keep (j) (hj : bits.testBit j = true) (ok : exactHit j) :
        (clear bits).testBit j = true := by
      apply (clear_first hit least j).mpr
      exact ⟨hj, Nat.lt_of_le_of_ne (least j hj) (by rintro rfl; contradiction)⟩
    cases result with
    | none => exact fun j hj ok => ih j (keep j hj ok) ok
    | some k =>
      obtain ⟨hk, ok, minK⟩ := ih
      exact ⟨((clear_first hit least k).mp hk).1, ok,
             fun j hj hj' => minK j (keep j hj hj') hj'⟩

end Fff.Lanes
