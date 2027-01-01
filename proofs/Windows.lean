import Std

namespace Fff.Windows

-- align_offset on a byte pointer advances to the next multiple of 64.
theorem aligned_buffer (address size capacity : Nat)
    (room : size + 63 ≤ capacity) :
    let pad := (64 - address % 64) % 64
    (address + pad) % 64 = 0 ∧ pad + size ≤ capacity := by
  dsimp
  omega

def overlap (n : Nat) : Nat := (n - 1 + 63) / 64 * 64
def stride (w n : Nat) : Nat := w - overlap n

theorem stride_bounds (w n : Nat) (wide : 128 ≤ w) (fits : n - 1 < w / 2) :
    0 < stride w n ∧ stride w n + (n - 1) ≤ w := by
  unfold stride overlap
  omega

-- The scanner takes the largest aligned step that still covers a crossing hit.
theorem largest_stride (w n s : Nat) (aligned : w % 64 = 0)
    (step : s % 64 = 0) (covers : s + (n - 1) ≤ w) :
    stride w n % 64 = 0 ∧ s ≤ stride w n := by
  unfold stride overlap
  omega

-- Each range is half-open. Read retries consume no input.
inductive Reads (file needle : Nat → UInt8) (size len : Nat) :
    Nat → List (Nat × Nat) → Prop where
  | last (p) : Reads file needle size len p [(p, size)]
  | aligned {p w rest}
      (wide : 128 ≤ w) (fits : len - 1 < w / 2) (more : p + w < size)
      (tail : Reads file needle size len (p + stride w len) rest) :
      Reads file needle size len p ((p, p + w) :: rest)
  | line {p k rest}
      (advance : p ≤ k) (more : k + 1 < size)
      (cut : file k = 10) (single : ∀ j, j < len → needle j ≠ 10)
      (tail : Reads file needle size len (k + 1) rest) :
      Reads file needle size len p ((p, k + 1) :: rest)

theorem progress {file needle size len p ranges}
    (trace : Reads file needle size len p ranges) :
    ranges.length ≤ size - p + 1 := by
  induction trace with
  | last => simp
  | aligned wide fits more _ ih =>
    have := (stride_bounds _ _ wide fits).1
    simp only [List.length_cons]
    omega
  | line advance more _ _ _ ih =>
    simp only [List.length_cons]
    omega

theorem covers {file needle size len p ranges}
    (trace : Reads file needle size len p ranges)
    (start : Nat) (after : p ≤ start) (fits : start + len ≤ size)
    (hit : ∀ j, j < len → file (start + j) = 10 → needle j = 10) :
    ∃ r ∈ ranges, r.1 ≤ start ∧ start + len ≤ r.2 := by
  induction trace with
  | last => exact ⟨_, List.mem_singleton_self _, after, fits⟩
  | @aligned p w rest wide room _ _ ih =>
    by_cases here : start + len ≤ p + w
    · exact ⟨_, List.mem_cons_self, after, here⟩
    · have := (stride_bounds w len wide room).2
      obtain ⟨r, hr, h⟩ := ih (by omega)
      exact ⟨r, List.mem_cons_of_mem _ hr, h⟩
  | @line p k rest _ _ cut single _ ih =>
    by_cases here : start + len ≤ k + 1
    · exact ⟨_, List.mem_cons_self, after, here⟩
    · have next : k + 1 ≤ start := by
        by_cases h : k + 1 ≤ start
        · exact h
        exfalso
        have inside : k - start < len := by omega
        apply single (k - start) inside
        apply hit _ inside
        rw [Nat.add_sub_of_le (show start ≤ k by omega)]
        exact cut
      obtain ⟨r, hr, h⟩ := ih next
      exact ⟨r, List.mem_cons_of_mem _ hr, h⟩

-- Check every byte except an optional final newline before reusing a single-line hit.
theorem single_line {file needle size len p ranges}
    (trace : Reads file needle size len p ranges)
    (checked : ∀ r ∈ ranges, ∀ k, r.1 ≤ k → k < r.2 → k + 1 < size → file k ≠ 10)
    (k : Nat) (after : p ≤ k) (inside : k + 1 < size) : file k ≠ 10 := by
  induction trace with
  | last => exact checked _ (List.mem_singleton_self _) k after (show k < size by omega) inside
  | @aligned p w rest wide fits more _ ih =>
    by_cases here : k < p + w
    · exact checked _ List.mem_cons_self k after here inside
    · have := (stride_bounds w len wide fits).2
      exact ih (fun r hr => checked _ (List.mem_cons_of_mem _ hr)) (by omega)
  | @line p n rest advance more cut _ _ ih =>
    by_cases here : k < n + 1
    · exact checked _ List.mem_cons_self k after here inside
    · exact ih (fun r hr => checked _ (List.mem_cons_of_mem _ hr)) (by omega)

def matchesAt (file : Nat → UInt8) (accept : Nat → UInt8 → Prop)
    (limit start len : Nat) : Prop :=
  start + len ≤ limit ∧ ∀ j, j < len → accept j (file (start + j))

theorem skip_window {file needle : Nat → UInt8} {size len : Nat}
    (nonempty : 0 < len)
    (miss : ∀ i, i < size → file i ≠ 10 ∧ file i ≠ needle 0) :
    (∀ i, i < size → file i ≠ 10) ∧
    ¬∃ p, matchesAt file (fun j b => b = needle j) size p len := by
  refine ⟨fun i hi => (miss i hi).1, ?_⟩
  rintro ⟨p, fits, ok⟩
  exact (miss p (by omega)).2 (ok 0 nonempty)

theorem fragment_hit {file accept offset size whole start len}
    (part : offset + size ≤ whole)
    (hit : matchesAt (fun i => file (offset + i)) accept size start len) :
    matchesAt file accept whole (offset + start) len := by
  obtain ⟨fits, ok⟩ := hit
  refine ⟨by omega, fun j hj => ?_⟩
  rw [Nat.add_assoc]
  exact ok j hj

theorem no_highlights {file accept front visible len}
    (clip : visible ≤ front)
    (miss : ¬∃ p, matchesAt file accept front p len) :
    ¬∃ p, matchesAt file accept visible p len := by
  rintro ⟨p, fits, ok⟩
  exact miss ⟨p, Nat.le_trans fits clip, ok⟩

def term (b : UInt8) : Bool := b == 10 || b == 13
def strip (line : List UInt8) : List UInt8 :=
  (line.reverse.dropWhile term).reverse

private theorem keeps_guard (xs tail : List UInt8) {b : UInt8} (keep : term b = false) :
    ∃ rest, (xs ++ b :: tail).dropWhile term = rest ++ b :: tail := by
  induction xs with
  | nil => exact ⟨[], by simp [keep]⟩
  | cons x xs ih =>
    cases hx : term x with
    | false => exact ⟨x :: xs, by simp [hx]⟩
    | true => simpa [hx] using ih

-- The UTF-8 cut depends on at most the display length plus one byte.
theorem display_prefix (front rest : List UInt8) {guard : UInt8}
    (keep : term guard = false) :
    (strip (front ++ guard :: rest)).take (front.length + 1) = front ++ [guard] := by
  obtain ⟨suffix, eq⟩ := keeps_guard rest.reverse front.reverse keep
  unfold strip
  rw [List.reverse_append, List.reverse_cons, List.append_assoc,
      List.singleton_append, eq, List.reverse_append, List.reverse_cons, List.reverse_reverse]
  simpa using (List.take_left :
    ((front ++ [guard]) ++ suffix.reverse).take (front ++ [guard]).length = front ++ [guard])

end Fff.Windows
