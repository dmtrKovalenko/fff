import Std

namespace Fff.Candidates

-- Each row carries its original byte offset and line number.
variable {Row : Type} (keep hit : Row → Bool)

def limit (cap : Nat) (rows : List Row) :=
  if cap = 0 then rows else rows.take cap

theorem retained (rows : List Row) (required : ∀ r, hit r → keep r) :
    (rows.filter keep).filter hit = rows.filter hit := by
  rw [List.filter_filter]
  have both : (fun r => hit r && keep r) = hit := by
    funext r
    cases h : hit r
    · simp
    · simp [required _ h]
  rw [both]

-- A complete scan, or enough accepted hits in a partial scan, permits reuse.
theorem same_results (scanned rest : List Row) (cap : Nat)
    (required : ∀ r, hit r → keep r)
    (enough : rest = [] ∨
      (0 < cap ∧ cap ≤ ((scanned.filter keep).filter hit).length)) :
    limit cap ((scanned.filter keep).filter hit) =
      limit cap ((scanned ++ rest).filter hit) := by
  rw [retained keep hit scanned required] at enough ⊢
  rcases enough with h | ⟨positive, full⟩
  · simp [h]
  · simp only [limit, Nat.ne_of_gt positive, if_false, List.filter_append]
    rw [List.take_append_of_le_length full]

-- The final hit in a partial scan must leave room for the requested trailing context.
theorem context_fits (rows last context : Nat) (valid : 0 < last)
    (accepted : last ≤ rows - context) :
    ∀ i, i ≤ context → last + i ≤ rows := by
  omega

-- A word is a bounded range of bytes. Values past its end are never compared.
structure Text where
  size : Nat
  byte : Nat → BitVec 8

def key (fold : Bool) (b : BitVec 8) :=
  if fold ∧ 65 ≤ b ∧ b ≤ 90 then b ||| 32 else b

def occurs (haystack word : Text) (start : Nat) (fold : Bool) : Prop :=
  start + word.size ≤ haystack.size ∧
    ∀ i, i < word.size → key fold (haystack.byte (start+i)) = key fold (word.byte i)

variable {line query cached second : Text} {pos shift next : Nat} {oldFold newFold : Bool}

-- A sensitive cache cannot serve a case-insensitive query.
theorem refinement (compatible : newFold → oldFold)
    (contains : occurs query cached shift oldFold)
    (hit : occurs line query pos newFold) :
    occurs line cached (pos + shift) oldFold := by
  obtain ⟨fits, sub⟩ := contains
  obtain ⟨room, matched⟩ := hit
  refine ⟨by omega, ?_⟩
  intro i hi
  rw [Nat.add_assoc]
  have eq := matched (shift + i) (by omega)
  refine Eq.trans ?_ (sub i hi)
  cases newFold with
  | true => rw [show oldFold = true from compatible rfl]; exact eq
  | false =>
    simp [key] at eq
    rw [eq]

-- When both filters require a second literal, it is still after the cached word.
theorem ordered (compatible : newFold → oldFold)
    (contains : occurs query cached shift oldFold)
    (hit : occurs line query pos newFold)
    (later : pos + query.size ≤ next) (tail : occurs line second next true) :
    ∃ i, occurs line cached i oldFold ∧ i + cached.size ≤ next ∧
      occurs line second next true := by
  have fits := contains.1
  exact ⟨pos + shift, refinement compatible contains hit, by omega, tail⟩

-- A miss remembered after folding both cases also excludes exact-case queries.
theorem remembered_miss (missing : ∀ i, ¬occurs line cached i true)
    (contains : occurs query cached shift true) :
    ∀ p, ¬occurs line query p newFold := by
  intro p h
  exact missing _ (refinement (fun _ => rfl) contains h)

-- The saved lines may be shared. Each file version has its own OnceLock for later misses.
def remember (slots : Nat → Option Text) (miss : Nat × Text) (file : Nat) :=
  if file = miss.1 ∧ (slots file).isNone then some miss.2 else slots file

variable {slots : Nat → Option Text} {file : Nat} {misses : List (Nat × Text)}

theorem first_wins (saved : slots file = some cached) :
    misses.foldl remember slots file = some cached := by
  induction misses generalizing slots with
  | nil => exact saved
  | cons miss rest ih => exact ih (slots := remember slots miss) (by simp [remember, saved])

theorem miss_origin (saved : misses.foldl remember slots file = some cached) :
    slots file = some cached ∨ (file, cached) ∈ misses := by
  induction misses generalizing slots with
  | nil => exact .inl saved
  | cons miss rest ih =>
    rcases ih (slots := remember slots miss) saved with h | h
    · unfold remember at h
      split at h
      · rename_i guard
        right
        rw [guard.1, ← Option.some.inj h]
        exact .head _
      · exact .inl h
    · exact .inr (.tail _ h)

theorem local_miss (data : Nat → Text)
    (absent : ∀ f w, (f, w) ∈ misses → ∀ i, ¬occurs (data f) w i true)
    (saved : misses.foldl remember (fun _ => none) file = some cached)
    (contains : occurs query cached shift true) :
    ∀ p, ¬occurs (data file) query p newFold := by
  rcases miss_origin saved with impossible | h
  · cases impossible
  · exact remembered_miss (absent file cached h) contains

theorem reuse (scanned rest : List Text) (cap : Nat) (kept found : Text → Bool)
    (compatible : newFold → oldFold)
    (contains : occurs query cached shift oldFold)
    (mandatory : ∀ r, found r → ∃ i, occurs r query i newFold)
    (saved : ∀ r i, occurs r cached i oldFold → kept r)
    (enough : rest = [] ∨
      (0 < cap ∧ cap ≤ ((scanned.filter kept).filter found).length)) :
    limit cap ((scanned.filter kept).filter found) =
      limit cap ((scanned ++ rest).filter found) := by
  apply same_results kept found scanned rest cap _ enough
  intro r accepted
  obtain ⟨_, h⟩ := mandatory r accepted
  exact saved r _ (refinement compatible contains h)

end Fff.Candidates
