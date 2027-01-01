import Std

namespace Fff.Budget

-- A claim is waiting for the byte update. A refund has released its file slot first.
structure State where
  count : Nat
  bytes : Nat
  claims : Nat
  live : List Nat
  refunds : List Nat

-- Each constructor after empty models one successful atomic counter change.
inductive Reachable (files limit : Nat) : State → Prop where
  | empty : Reachable files limit ⟨0, 0, 0, [], []⟩
  | claim {n b p live due}
      (prev : Reachable files limit ⟨n, b, p, live, due⟩) (room : n + 1 ≤ files) :
      Reachable files limit ⟨n + 1, b, p + 1, live, due⟩
  | cancel {n b p live due}
      (prev : Reachable files limit ⟨n, b, p + 1, live, due⟩) :
      Reachable files limit ⟨n - 1, b, p, live, due⟩
  | reserve {n b p live due size}
      (prev : Reachable files limit ⟨n, b, p + 1, live, due⟩) (room : b + size ≤ limit) :
      Reachable files limit ⟨n, b + size, p, size :: live, due⟩
  | release {n b p left size right due}
      (prev : Reachable files limit ⟨n, b, p, left ++ size :: right, due⟩) :
      Reachable files limit ⟨n - 1, b, p, left ++ right, size :: due⟩
  | refund {n b p live left size right}
      (prev : Reachable files limit ⟨n, b, p, live, left ++ size :: right⟩) :
      Reachable files limit ⟨n, b - size, p, live, left ++ right⟩

private theorem sum_append (a b : List Nat) : (a ++ b).sum = a.sum + b.sum := by
  induction a <;> simp [*, Nat.add_assoc]

variable {files limit : Nat} {s : State}

theorem accounting (trace : Reachable files limit s) :
    s.count = s.claims + s.live.length ∧ s.bytes = s.live.sum + s.refunds.sum ∧
      s.count ≤ files ∧ s.bytes ≤ limit := by
  induction trace <;> simp_all [sum_append] <;> omega

theorem no_underflow (trace : Reachable files limit s) :
    (0 < s.claims ∨ s.live ≠ [] → 0 < s.count) ∧
      ∀ size ∈ s.refunds, size ≤ s.bytes := by
  obtain ⟨h, k, _⟩ := accounting trace
  constructor
  · rintro (pos | nonempty)
    · omega
    · have := List.length_pos_iff.mpr nonempty
      omega
  · intro size mem
    obtain ⟨l, r, eq⟩ := List.append_of_mem mem
    rw [eq, sum_append, List.sum_cons] at k
    omega

theorem drained (trace : Reachable files limit s)
    (idle : s.claims = 0) (empty : s.live = []) (paid : s.refunds = []) :
    s.count = 0 ∧ s.bytes = 0 := by
  have := accounting trace
  simp_all

end Fff.Budget
