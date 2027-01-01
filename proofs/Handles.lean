import Std

namespace Fff.Handles

-- Follow one raw slab key through any number of generations, and one reader.
structure Entry where
  owner : Nat
  version : Nat

inductive Phase where
  | ready | live | retired

structure State where
  names : Nat → Bool
  slot : Option (Entry × Phase)
  pin : Option Entry

def set (names : Nat → Bool) (file : Nat) (value : Bool) :=
  fun i => if i = file then value else names i

-- Changes to any other raw key are invisible in this projection.
inductive Step : State → State → Prop
  | insert {h p} (e) : Step ⟨h, none, p⟩ ⟨h, some (e, .ready), p⟩
  | publish {h p e} :
      Step ⟨h, some (e, .ready), p⟩ ⟨set h e.owner true, some (e, .live), p⟩
  | lose {h p e} :
      Step ⟨h, some (e, .ready), p⟩ ⟨h, some (e, .retired), p⟩
  | discard {h : Nat → Bool} {p e file} (cas : h file = true) :
      Step ⟨h, some (e, .live), p⟩ ⟨set h file false, some (e, .retired), p⟩
  | pin {h e phase} :
      Step ⟨h, some (e, phase), none⟩ ⟨h, some (e, phase), some e⟩
  | drop {h slot e} : Step ⟨h, slot, some e⟩ ⟨h, slot, none⟩
  | reclaim {h e} : Step ⟨h, some (e, .retired), none⟩ ⟨h, none, none⟩

inductive Reachable : State → Prop
  | empty : Reachable ⟨fun _ => false, none, none⟩
  | next {a b} (prev : Reachable a) (move : Step a b) : Reachable b

variable {s t : State} {e : Entry} {file : Nat}

theorem consistent (trace : Reachable s) :
    (∀ i, s.names i = true ↔ ∃ v, s.slot = some (v, .live) ∧ i = v.owner) ∧
    (∀ v, s.pin = some v → ∃ phase, s.slot = some (v, phase)) := by
  induction trace with
  | empty => simp
  | next _ move ih =>
    cases move <;> simp [set] at *
    all_goals grind

-- The reader may have loaded the key arbitrarily long before pinning the entry.
theorem recheck (trace : Reachable s) (held : s.pin = some e) (again : s.names file = true) :
    e.owner = file ∧ s.slot = some (e, .live) := by
  obtain ⟨names, pins⟩ := consistent trace
  obtain ⟨v, live, rfl⟩ := (names file).mp again
  obtain ⟨phase, pinned⟩ := pins e held
  rw [live] at pinned
  cases pinned
  exact ⟨rfl, live⟩

inductive WhilePinned : State → State → Prop
  | refl {s} : WhilePinned s s
  | next {a b c} (prev : WhilePinned a b) (move : Step b c) (kept : c.pin ≠ none) :
      WhilePinned a c

private theorem stays_retired (steps : WhilePinned s t)
    (spent : s.slot = some (e, .retired)) (held : s.pin = some e) :
    t.slot = some (e, .retired) ∧ t.pin = some e := by
  induction steps with
  | refl => exact ⟨spent, held⟩
  | next _ move kept ih => cases move <;> simp_all

theorem no_second_discard (trace : Reachable s) (steps : WhilePinned s t)
    (spent : s.slot = some (e, .retired)) (held : s.pin = some e) :
    t.names file = false := by
  have ⟨retired, pinned⟩ := stays_retired steps spent held
  have valid : Reachable t := by
    clear retired pinned spent held
    induction steps with
    | refl => exact trace
    | next _ move _ ih => exact .next ih move
  cases named : t.names file with
  | false => rfl
  | true =>
    have live := (recheck valid pinned named).2
    simp [retired] at live

end Fff.Handles
