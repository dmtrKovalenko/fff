import Std

namespace Fff.Counts

abbrev Row := Fin 128 → UInt8

def step (n b : UInt8) : UInt8 := n + if b == 10 then 1 else 0

theorem lane (xs : List UInt8) (n : UInt8) (bound : n.toNat + xs.length ≤ 255) :
    (xs.foldl step n).toNat = n.toNat + xs.count 10 := by
  induction xs generalizing n with
  | nil => simp
  | cons b bs ih =>
    simp only [List.length_cons] at bound
    rw [List.foldl_cons, ih, List.count_cons]
    all_goals cases h : b == 10 <;> simp [step, h, UInt8.toNat_add] <;> omega

theorem tail_count (tail : List UInt8) (short : tail.length < 128) :
    (tail.foldl step 0).toNat = tail.count 10 := by
  rw [lane _ 0 (by simp; omega)]
  simp

def bytes (rows : List Row) (columns : List (Fin 128)) :=
  (rows.map fun r => columns.map r).flatten

theorem column (rows : List Row) (i : Fin 128) (is : List (Fin 128)) :
    (bytes rows (i :: is)).count 10 =
    (rows.map fun r => r i).count 10 + (bytes rows is).count 10 := by
  induction rows with
  | nil => simp [bytes]
  | cons r rs ih =>
    simp only [bytes, List.map_cons, List.flatten_cons, List.count_append, List.count_cons] at *
    omega

theorem group (rows : List Row) (columns : List (Fin 128)) (bound : rows.length ≤ 255) :
    (columns.map fun i => ((rows.map fun r => r i).foldl step 0).toNat).sum =
    (bytes rows columns).count 10 := by
  induction columns with
  | nil =>
    clear bound
    induction rows <;> simp_all [bytes]
  | cons i is ih =>
    rw [List.map_cons, List.sum_cons, ih, column, lane _ 0 (by simpa)]
    simp

def striped (rows : List Row) :=
  ((List.finRange 128).map fun i => ((rows.map fun r => r i).foldl step 0).toNat).sum

def joined (groups : List (List Row)) (tail : List UInt8) :=
  (groups.map fun rows => bytes rows (List.finRange 128)).flatten ++ tail

theorem exact (groups : List (List Row)) (tail : List UInt8)
    (bounded : ∀ rows ∈ groups, rows.length ≤ 255) (short : tail.length < 128) :
    (tail.foldl step 0).toNat + (groups.map striped).sum = (joined groups tail).count 10 := by
  have eq : groups.map striped =
      groups.map (fun rows => (bytes rows (List.finRange 128)).count 10) :=
    List.map_congr_left fun rows h => group rows _ (bounded rows h)
  rw [eq, joined, List.count_append, List.count_flatten, List.map_map,
    tail_count tail short, Nat.add_comm]
  rfl

theorem fits (groups : List (List Row)) (tail : List UInt8)
    (bounded : ∀ rows ∈ groups, rows.length ≤ 255) (short : tail.length < 128)
    (size : (joined groups tail).length < 2^64) :
    (tail.foldl step 0).toNat + (groups.map striped).sum < 2^64 := by
  rw [exact groups tail bounded short]
  exact Nat.lt_of_le_of_lt List.count_le_length size

end Fff.Counts
