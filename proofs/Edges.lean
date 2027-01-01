import Std

namespace Fff.Edges

-- In traversal order, a piece contributes its first possible byte. Reverse for last bytes.
abbrev Edge := Option (List UInt8)

def covers (e : Edge) (x : UInt8) : Prop :=
  match e with
  | none => True
  | some xs => x ∈ xs

def add (e : Edge) (x : UInt8) : Edge :=
  match e with
  | none => none
  | some xs =>
    if x ∈ xs then some xs
    else if xs.length = 16 then none
    else some (xs ++ [x])

theorem added (e : Edge) (x y : UInt8) (h : covers e y ∨ y = x) :
    covers (add e x) y := by
  cases e with
  | none => trivial
  | some xs =>
    by_cases hx : x ∈ xs
    · rw [show add (some xs) x = some xs by simp [add, hx]]
      exact h.elim id (fun hy => hy.symm ▸ hx)
    · by_cases full : xs.length = 16
      · simp [add, hx, full, covers]
      · simpa [add, hx, full, covers] using h

def extend (e f : Edge) : Edge :=
  match f with
  | none => none
  | some xs => xs.foldl add e

theorem extended (e f : Edge) (x : UInt8) (h : covers e x ∨ covers f x) :
    covers (extend e f) x := by
  cases f with
  | none => trivial
  | some xs =>
    induction xs generalizing e with
    | nil => simpa [covers, extend] using h
    | cons y ys ih =>
      simp only [covers, List.mem_cons] at h
      apply ih
      rcases h with h | h | h
      · exact .inl (added _ _ _ (.inl h))
      · exact .inl (added _ _ _ (.inr h))
      · exact .inr h

structure Piece where
  text : List UInt8
  edge : Edge
  more : Bool

def sound (p : Piece) : Prop :=
  (p.text = [] → p.more = true) ∧ (∀ x ∈ p.text.head?, covers p.edge x)

def collect (e : Edge) : List Piece → Edge
  | [] => e
  | p :: ps =>
    let next := extend e p.edge
    if p.more then collect next ps else next

theorem retained (e : Edge) (ps : List Piece) (x : UInt8) (h : covers e x) :
    covers (collect e ps) x := by
  induction ps generalizing e with
  | nil => exact h
  | cons p ps ih =>
    have keep := extended e p.edge x (.inl h)
    cases flag : p.more <;> simp only [collect, flag, Bool.false_eq_true, ↓reduceIte]
    · exact keep
    · exact ih _ keep

theorem concat (e : Edge) (ps : List Piece) (x : UInt8)
    (valid : ∀ p ∈ ps, sound p) (front : x ∈ (ps.flatMap Piece.text).head?) :
    covers (collect e ps) x := by
  induction ps generalizing e with
  | nil => simp at front
  | cons p ps ih =>
    obtain ⟨nullable, accepts⟩ := valid p (by simp)
    cases hp : p.text with
    | nil =>
      simp only [collect, nullable hp, ↓reduceIte]
      apply ih _ (fun q h => valid q (by simp [h]))
      simpa [hp] using front
    | cons b bs =>
      have hit : x ∈ p.text.head? := by simpa [hp] using front
      have keep := extended e p.edge x (.inr (accepts x hit))
      cases flag : p.more <;> simp only [collect, flag, Bool.false_eq_true, ↓reduceIte]
      · exact keep
      · exact retained _ _ _ keep

theorem alternatives (e : Edge) (ps : List Piece) (p : Piece) (x : UInt8)
    (all : ∀ q ∈ ps, q.more = true) (chosen : p ∈ ps)
    (valid : sound p) (hit : x ∈ p.text.head?) : covers (collect e ps) x := by
  induction ps generalizing e with
  | nil => simp at chosen
  | cons q qs ih =>
    simp only [collect, all q (by simp), ↓reduceIte]
    rcases List.mem_cons.mp chosen with rfl | h
    · exact retained _ _ _ (extended _ _ _ (.inr (valid.2 x hit)))
    · exact ih _ (fun a ha => all a (by simp [ha])) h

end Fff.Edges
