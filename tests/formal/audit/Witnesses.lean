-- Elaborate after PerceusMemory.lean. These examples challenge the statements,
-- independently of whether the compiler or VM can reach the witness states.
namespace QuickJsOxide.Formal.Audit

def rc : RcTable := fun x => if x = 0 then rcUniqueParent else rcUniqueLeaf
def start : HeapSlots := fun x => if x = 0 then [.obj 1] else []

theorem start_valid : TreeHeapConsistent rc start := by
  constructor
  · intro o id h hm
    by_cases ho : o = 0
    · subst o; exact False.elim (h rfl)
    · simp [start, ho] at hm
  · intro a b id ha hb _
    by_cases h₁ : a = 0
    · by_cases h₂ : b = 0
      · exact h₁.trans h₂.symm
      · simp [start, h₂] at hb
    · simp [start, h₁] at ha

-- A second ownership edge with the same parent passes the push theorem.
theorem duplicate_slot :
    let heap : HeapSlots := fun o => if o = 0 then arrayPush (start 0) (.obj 1) else start o
    let next := upgradeArrayRcForVal rc 0 (.obj 1)
    TreeHeapConsistent next heap ∧ isUniqueRc (next 1) = true ∧
      heap 0 = [.obj 1, .obj 1] := by
  refine ⟨?_, rfl, rfl⟩
  apply array_push_in_place_preserves_tree rc start 0 (.obj 1) start_valid rfl
  intro id h
  cases h
  exact Or.inr ⟨rfl, by decide, fun o ho => by simp [start, ho]⟩

-- Take the only element, then supply the parent itself as the replacement.
theorem self_cycle :
    let taken : HeapSlots := fun o => if o = 0 then setSlot (start 0) 0 (.prim 0) else start o
    let heap : HeapSlots := fun o => if o = 0 then setSlot (taken 0) 0 (.obj 0) else taken o
    TreeHeapConsistent rc heap ∧ isUniqueRc (rc 0) = true ∧ heap 0 = [.obj 0] := by
  refine ⟨?_, rfl, rfl⟩
  exact (reuse_array_with_in_place_preserves_tree rc start 0 1 0 0 start_valid
    rfl rfl (by simp [start]) (by decide)
    (fun o ho => by simp [start, ho]) (by decide) (by decide)).2

-- The model allows overwriting a previous backing. Compare the Rust early return.
theorem repeated_inflation (h : PackedHandle) :
    let once := coldInflate ⟨fun _ => none⟩ h 7
    once.inflated h = some 7 ∧ (coldInflate once h 8).inflated h = some 8 := by
  exact ⟨cold_inflate_maps_target .., cold_inflate_maps_target ..⟩

#print axioms duplicate_slot
#print axioms self_cycle
#print axioms repeated_inflation
end QuickJsOxide.Formal.Audit
