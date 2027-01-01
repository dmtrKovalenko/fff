import Std

namespace Fff.Blocks

local notation "Byte" => BitVec 8
local notation "Word" => BitVec 64
abbrev Bytes := Nat → Byte
abbrev Table := Nat → Byte

def lower (b : Byte) : Byte :=
  if 65 ≤ b ∧ b ≤ 90 then b ||| 32 else b

def pack (a b c d e f : Byte) : Word :=
  0#16 ++ f ++ e ++ d ++ c ++ b ++ a

def block (xs : Bytes) (i : Nat) : Word :=
  pack (xs i) (xs (i+1)) (xs (i+2)) (xs (i+3)) (xs (i+4)) (xs (i+5))

def step (w : Word) (a b : Byte) : Word :=
  (w >>> 16) ||| ((b ++ a).zeroExtend 64 <<< 32)

def hash (w : Word) : Word :=
  (w ||| 0x202020202020) * 0x9e3779b97f4a7c15

def slot (size : Nat) (w : Word) : Nat :=
  ((hash w) >>> 44).toNat &&& (size - 1)

def mask (w : Word) : Byte :=
  1 <<< ((hash w) >>> 61).toNat

theorem slot_bound (size : Nat) (h : 0 < size) (w : Word) : slot size w < size :=
  Nat.lt_of_le_of_lt Nat.and_le_right (by omega : size - 1 < size)

theorem mask_nonzero (w : Word) : mask w ≠ 0 := by
  let n := ((hash w) >>> 61).toNat
  have hn : n < 8 := by
    dsimp [n]
    rw [Nat.shiftRight_eq_div_pow]
    have := (hash w).isLt
    omega
  intro h
  change (1#8 <<< n) = 0 at h
  have := congrArg (fun x : Byte => x.getLsbD n) h
  simp [hn] at this

theorem step_pack (a b c d e f g h : Byte) :
    step (pack a b c d e f) g h = pack c d e f g h := by
  apply BitVec.eq_of_getLsbD_eq_iff.mpr
  intro i hi
  simp only [step, pack, BitVec.zeroExtend, BitVec.getLsbD_or, BitVec.getLsbD_ushiftRight,
    BitVec.getLsbD_shiftLeft, BitVec.getLsbD_setWidth, BitVec.getLsbD_append, BitVec.getLsbD_zero]
  grind (splits := 18) only [BitVec.getLsbD_of_ge]

private theorem lower_or (x : Byte) : lower x ||| 32 = x ||| 32 := by
  unfold lower
  split <;> simp [BitVec.or_assoc]

private theorem fold_byte (x y : Byte) (h : lower x = lower y) :
    x ||| 32 = y ||| 32 := by
  rw [← lower_or x, ← lower_or y, h]

private theorem fold_pack (a b c d e f : Byte) :
    pack a b c d e f ||| 0x202020202020 =
    pack (a ||| 32) (b ||| 32) (c ||| 32) (d ||| 32) (e ||| 32) (f ||| 32) := by
  change pack a b c d e f ||| pack 32 32 32 32 32 32 = _
  unfold pack
  repeat rw [BitVec.or_append]
  rw [BitVec.or_self]

theorem same_hash (xs ys : Bytes) (i j : Nat)
    (h : ∀ k, k < 6 → lower (xs (i+k)) = lower (ys (j+k))) :
    hash (block xs i) = hash (block ys j) := by
  unfold hash block
  rw [fold_pack, fold_pack (ys j)]
  have eq := fun k hk => fold_byte _ _ (h k hk)
  rw [show xs i ||| 32 = ys j ||| 32 from eq 0 (by decide), eq 1 (by decide),
      eq 2 (by decide), eq 3 (by decide), eq 4 (by decide), eq 5 (by decide)]

def wordAt (xs : Bytes) : Nat → Word
  | 0 => 0
  | k + 1 => step (wordAt xs k) (xs (2*k)) (xs (2*k+1))

private theorem wordAt_packed (xs : Bytes) (k : Nat) :
    ∃ a b c d e f, wordAt xs k = pack a b c d e f := by
  induction k with
  | zero => exact ⟨0, 0, 0, 0, 0, 0, by rw [wordAt]; rfl⟩
  | succ k ih =>
    obtain ⟨a,b,c,d,e,f,h⟩ := ih
    rw [wordAt, h, step_pack]
    exact ⟨_, _, _, _, _, _, rfl⟩

-- Each read starts with at most 48 occupied bits. Inserting the next pair cannot overlap them.
theorem disjoint_step (xs : Bytes) (k : Nat) (a b : Byte) :
    step (wordAt xs k) a b =
      ((wordAt xs k >>> 16) ^^^ ((b ++ a).zeroExtend 64 <<< 32)) := by
  obtain ⟨c,d,e,f,g,h,packed⟩ := wordAt_packed xs k
  rw [packed]
  apply BitVec.eq_of_getLsbD_eq_iff.mpr
  intro i hi
  simp only [step, pack, BitVec.zeroExtend, BitVec.getLsbD_or, BitVec.getLsbD_xor,
    BitVec.getLsbD_ushiftRight, BitVec.getLsbD_shiftLeft, BitVec.getLsbD_setWidth,
    BitVec.getLsbD_append, BitVec.getLsbD_zero]
  grind (splits := 18) only [BitVec.getLsbD_of_ge]

theorem wordAt_block (xs : Bytes) (k : Nat) : wordAt xs (k+3) = block xs (2*k) := by
  obtain ⟨a,b,c,d,e,f,h⟩ := wordAt_packed xs k
  rw [wordAt, wordAt, wordAt, h, step_pack, step_pack, step_pack]
  simp only [block, Nat.mul_add, Nat.add_assoc]

def insert (size : Nat) (w : Word) (t : Table) : Table :=
  fun i => if i = slot size w then t i ||| mask w else t i

def marked (size : Nat) (w : Word) (t : Table) : Prop :=
  t (slot size w) &&& mask w ≠ 0

def record (xs : Bytes) (size : Nat) : Nat → Table
  | 0 => fun _ => 0
  | k + 1 => insert size (wordAt xs (k+1)) (record xs size k)

-- Each non-final chunk accepted by is_binary ends on a pair boundary.
def chunk (xs : Bytes) (size base : Nat) (s : Word × Table) : Nat → Word × Table
  | 0 => s
  | k + 1 =>
    let (last, bits) := chunk xs size base s k
    let i := base + 2*k
    let w := step last (xs i) (xs (i+1))
    (w, insert size w bits)

theorem chunk_eq (xs : Bytes) (size base n : Nat) :
    chunk xs size (2*base) (wordAt xs base, record xs size base) n =
      (wordAt xs (base+n), record xs size (base+n)) := by
  induction n with
  | zero => simp [chunk]
  | succ n ih => rw [chunk, ih, ← Nat.add_assoc, record, wordAt, Nat.mul_add]

-- Only successful, nonempty reads advance the offset. Interrupted reads leave it unchanged.
inductive Staged (xs : Bytes) (size bytes : Nat) : Nat → Word × Table → Prop where
  | start : Staged xs size bytes 0 (0, fun _ => 0)
  | read {p n s} (prev : Staged xs size bytes p s) (positive : 0 < n)
      (keep : p + n < bytes → (p + n) % 2 = 0) :
      Staged xs size bytes (p + n) (chunk xs size p s (n / 2))

theorem staged_eq {xs size bytes p s} (run : Staged xs size bytes p s) (fits : p ≤ bytes) :
    (p < bytes → p % 2 = 0) ∧ s = (wordAt xs (p / 2), record xs size (p / 2)) := by
  induction run with
  | start => exact ⟨fun _ => rfl, rfl⟩
  | @read p n s _ positive keep ih =>
    obtain ⟨align, rfl⟩ := ih (by omega)
    have := align (by omega)
    have pairs : p / 2 + n / 2 = (p + n) / 2 := by omega
    have pos : 2 * (p / 2) = p := by omega
    have eq := chunk_eq xs size (p / 2) (n / 2)
    rw [pos, pairs] at eq
    exact ⟨keep, eq⟩

private theorem dist (a b c : Byte) :
    (a ||| b) &&& c = (a &&& c) ||| (b &&& c) := by
  ext i
  simp [Bool.and_or_distrib_right]

private theorem set_bit (a b : Byte) (h : b ≠ 0) : (a ||| b) &&& b ≠ 0 := by
  rw [dist, BitVec.and_self]
  exact fun hn => h (BitVec.or_eq_zero_iff.mp hn).2

private theorem keep_bit (a b c : Byte) (h : a &&& c ≠ 0) :
    (a ||| b) &&& c ≠ 0 := by
  rw [dist]
  exact fun hn => h (BitVec.or_eq_zero_iff.mp hn).1

theorem recorded (xs : Bytes) (size i n : Nat) (h : i + 3 ≤ n) :
    marked size (block xs (2*i)) (record xs size n) := by
  induction h with
  | refl =>
    rw [record, wordAt_block]
    simp only [marked, insert, if_true]
    exact set_bit _ _ (mask_nonzero _)
  | @step n _ ih =>
    rw [record]
    unfold marked insert
    split
    · exact keep_bit _ _ _ ih
    · exact ih

def passes (size : Nat) (t : Table) (needle : Bytes) (len start : Nat) : Prop :=
  ∀ k, start + 2*k + 6 ≤ len → marked size (block needle (start + 2*k)) t

def possible (size : Nat) (t : Table) (needle : Bytes) (len : Nat) : Prop :=
  len < 7 ∨ passes size t needle len 0 ∨ passes size t needle len 1

theorem no_false_negatives (file needle : Bytes) (size bytes off len : Nat)
    (fits : off + len ≤ bytes)
    (occurs : ∀ j, j < len → lower (file (off+j)) = lower (needle j)) :
    possible size (record file size (bytes / 2)) needle len := by
  have align : passes size (record file size (bytes / 2)) needle len (off % 2) := by
    intro k hk
    let j := off % 2 + 2*k
    let i := (off+j)/2
    have hi : 2*i = off + j := by unfold i j; omega
    have done : i + 3 ≤ bytes / 2 := by unfold i j; omega
    have same : hash (block file (2*i)) = hash (block needle j) := by
      apply same_hash
      intro a ha
      rw [hi, Nat.add_assoc]
      exact occurs (j+a) (by unfold j; omega)
    have mem := recorded file size i (bytes / 2) done
    unfold marked slot mask at mem
    rw [same] at mem
    exact mem
  rcases Nat.mod_two_eq_zero_or_one off with h | h
  · exact Or.inr (Or.inl (h ▸ align))
  · exact Or.inr (Or.inr (h ▸ align))

theorem stamped_match {file size bytes s} (run : Staged file size bytes bytes s)
    (needle : Bytes) (off len : Nat) (fits : off + len ≤ bytes)
    (occurs : ∀ j, j < len → lower (file (off+j)) = lower (needle j)) :
    possible size s.2 needle len := by
  rw [(staged_eq run (Nat.le_refl bytes)).2]
  exact no_false_negatives file needle size bytes off len fits occurs

-- Same odd-length vector as the Rust test, including two slot collisions.
private def sample (i : Nat) : Byte :=
  [0x41, 0x62, 0x43, 0x64, 0x45, 0xff, 0x47, 0x48, 0x49, 0x6a, 0x4b, 0x3f, 0x2a].getD i 0

example : wordAt sample 6 = 0x3f4b6a494847 ∧
    (List.range 8).map (record sample 8 6) = [0, 0, 64, 0, 0, 3, 10, 0] := by decide

-- Without the odd-read guard, a split after byte three discards a real seven-byte hit.
private def splitBits : Table :=
  (chunk sample 8 3 (chunk sample 8 0 (0, fun _ => 0) 1) 2).2

example : ¬ possible 8 splitBits sample 7 := by
  rintro (short | even | odd)
  · omega
  · have missing : ¬ marked 8 (block sample 0) splitBits := by unfold marked; decide
    exact missing (even 0 (by decide))
  · have missing : ¬ marked 8 (block sample 1) splitBits := by unfold marked; decide
    exact missing (odd 0 (by decide))

end Fff.Blocks
