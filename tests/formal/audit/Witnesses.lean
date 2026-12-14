-- Elaborate after PerceusMemory.lean. Verifies that the previously reported
-- model counterexamples (duplicate unique slot, unique self-cycle, and
-- overwriting a cold-inflated backing object) are all provably refuted by the
-- hardened definitions in `PerceusMemory.lean`.
namespace QuickJsOxide.Formal.Audit

def rc : RcTable := fun x => if x = 0 then rcUniqueParent else rcUniqueLeaf
def start : HeapSlots := fun x => if x = 0 then [.obj 1] else []

theorem start_valid : TreeHeapConsistent rc start := by
  refine ⟨?_, ?_, ?_⟩
  · intro o id h hm
    by_cases ho : o = 0
    · subst o; exact False.elim (h rfl)
    · simp [start, ho] at hm
  · intro a b k₁ k₂ id ha hb _
    by_cases h₁ : a = 0
    · subst h₁
      by_cases h₂ : b = 0
      · subst h₂
        cases k₁ with
        | zero =>
          cases k₂ with
          | zero => exact ⟨rfl, rfl⟩
          | succ k₂' => simp [start] at hb
        | succ k₁' => simp [start] at ha
      · simp [start, h₂] at hb
    · simp [start, h₁] at ha
  · intro o hcyc
    have hstep : ∀ u v, UniquePath rc start u v → u = 0 ∧ v = 1 := by
      intro u v hp
      induction hp with
      | @step a b hedge =>
        rcases hedge with ⟨_, hm⟩
        by_cases hu : a = 0
        · subst hu
          simp [start] at hm
          exact ⟨rfl, hm⟩
        · simp [start, hu] at hm
      | @trans a b c hedge _ ih =>
        rcases hedge with ⟨_, hm⟩
        by_cases hu : a = 0
        · subst hu
          simp [start] at hm
          have h10 : (1 : ObjId) = 0 := by
            rw [hm] at ih
            exact ih.1
          cases h10
        · simp [start, hu] at hm
    have h01 := hstep o o hcyc
    have h0ne1 : (0 : ObjId) ≠ 1 := by decide
    exact h0ne1 (h01.1.symm.trans h01.2)

-- Refutation 1: Duplicate unique child in two distinct slots of the same parent
-- is rejected by `TreeHeapConsistent`.
theorem duplicate_slot_refuted :
    let heap : HeapSlots := fun o => if o = 0 then arrayPush (start 0) (.obj 1) else start o
    let next := upgradeArrayRcForVal rc 0 (.obj 1)
    ¬ TreeHeapConsistent next heap := by
  intro heap next htree
  have hm0 : (heap 0)[0]? = some (.obj 1) := rfl
  have hm1 : (heap 0)[1]? = some (.obj 1) := rfl
  have huniq : isUniqueRc (next 1) = true := rfl
  have heq := (htree.2.1 0 0 0 1 1 hm0 hm1 huniq).2
  cases heq

-- Refutation 2: A unique self-cycle (`heap 0 = [.obj 0]`) is rejected by
-- `TreeHeapConsistent` acyclicity.
theorem self_cycle_refuted :
    let heap : HeapSlots := fun o => if o = 0 then [.obj 0] else start o
    ¬ TreeHeapConsistent rc heap := by
  intro heap htree
  apply htree.2.2 0
  exact UniquePath.step ⟨rfl, by simp [heap]⟩

-- Refutation 3: Cold inflation is idempotent and cannot overwrite an existing
-- backing object mapping.
theorem repeated_inflation_refuted (h : PackedHandle) :
    let once := coldInflate ⟨fun _ => none⟩ h 7
    ¬ (once.inflated h = some 7 ∧ (coldInflate once h 8).inflated h = some 8) := by
  intro once ⟨_, h8⟩
  exact cold_inflate_forbids_overwrite h h8

#print axioms duplicate_slot_refuted
#print axioms self_cycle_refuted
#print axioms repeated_inflation_refuted
end QuickJsOxide.Formal.Audit
