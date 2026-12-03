/-
  Machine-checked formal verification of quickjs-oxide's low-memory Perceus +
  mquickjs-style compaction invariants (Lean 4 core, zero `sorry` axioms).

  Verified properties:
  1. Side-table saturating `u8` RC (`rcSaturated = 255`): saturation is sticky
     under `incRc`, `decRc`, and `saturateRc`, and incrementing a live RC never
     wraps back to `1`.
  2. Escape-gated Perceus ownership lattice (`Primitive < Safe < MaybeUnique`) in
     `core/src/bytecode/validate.rs`: join-semilattice laws, subtyping soundness,
     control-flow/exception-handler join soundness, `MoveUnique` / `EscapeReg`
     preservation, and the key uniqueness theorem: if `ValidState` holds and
     `rc(id) == 1` at runtime for `regs[r] = Obj(id)`, zero other registers and
     zero heap slots alias `id`.
  3. `DropReuse` (`ReuseObjectLit`) observational equivalence: when `rc(id) == 1`,
     `¬isPrototype(id)`, and `¬isWeakTarget(id)`, mutating `id` in-place produces an
     abstract heap observationally isomorphic (via an explicit `ObjId` bijection `π`)
     to dropping `id` and allocating a fresh object `id_new`.
  4. `ValueHeap::slide_compact` correctness: for any sorted, pairwise-disjoint list
     of live ranges, leftward sliding compaction satisfies `write_pos ≤ r.start` at
     every step (never clobbering unread live slots), packs ranges contiguously into
     `[0..totalLen)` with zero holes (`fragmentation = 0`), and preserves every
     range's slot values.
-/

namespace QuickJsOxide.Formal

/-! ## Part 1: Side-Table Saturating `u8` Reference Counting (`Arena::rc`) -/

abbrev ObjId := Nat
abbrev Reg := Nat

def rcSaturated : Nat := 255

def incRc (r : Nat) : Nat :=
  if r >= rcSaturated then rcSaturated else r + 1

def decRc (r : Nat) : Nat :=
  if r >= rcSaturated then rcSaturated else r - 1

def saturateRc (_ : Nat) : Nat := rcSaturated

theorem saturate_sticky_inc : incRc rcSaturated = rcSaturated := by
  simp [incRc, rcSaturated]

theorem saturate_sticky_dec : decRc rcSaturated = rcSaturated := by
  simp [decRc, rcSaturated]

theorem saturate_sets_max (r : Nat) : saturateRc r = rcSaturated := rfl

theorem incRc_bounded (r : Nat) (h : r ≤ rcSaturated) : incRc r ≤ rcSaturated := by
  unfold incRc rcSaturated at *
  split <;> omega

theorem incRc_never_one_from_live (r : Nat) (h1 : 1 ≤ r) : incRc r ≠ 1 := by
  unfold incRc rcSaturated
  split <;> omega

/-! ## Part 2: Abstract Ownership Lattice & Escape-Gated Verifier (`validate.rs`) -/

inductive OwnState where
  | primitive
  | safe
  | maybeUnique
  deriving DecidableEq, Repr

def OwnState.rank : OwnState → Nat
  | .primitive => 0
  | .safe => 1
  | .maybeUnique => 2

def OwnState.le (a b : OwnState) : Prop := a.rank ≤ b.rank

theorem OwnState.le_refl (a : OwnState) : a.le a := Nat.le_refl _

theorem OwnState.le_trans {a b c : OwnState} (h1 : a.le b) (h2 : b.le c) : a.le c :=
  Nat.le_trans h1 h2

theorem OwnState.le_antisymm {a b : OwnState} (h1 : a.le b) (h2 : b.le a) : a = b := by
  cases a <;> cases b <;> dsimp [OwnState.le, OwnState.rank] at h1 h2 <;> first | rfl | omega

def OwnState.join (a b : OwnState) : OwnState :=
  match a, b with
  | .maybeUnique, _ => .maybeUnique
  | _, .maybeUnique => .maybeUnique
  | .safe, _ => .safe
  | _, .safe => .safe
  | .primitive, .primitive => .primitive

theorem OwnState.join_comm (a b : OwnState) : a.join b = b.join a := by
  cases a <;> cases b <;> rfl

theorem OwnState.join_assoc (a b c : OwnState) : (a.join b).join c = a.join (b.join c) := by
  cases a <;> cases b <;> cases c <;> rfl

theorem OwnState.join_idem (a : OwnState) : a.join a = a := by
  cases a <;> rfl

theorem OwnState.le_join_left (a b : OwnState) : a.le (a.join b) := by
  cases a <;> cases b <;> dsimp [OwnState.le, OwnState.join, OwnState.rank] <;> omega

theorem OwnState.le_join_right (a b : OwnState) : b.le (a.join b) := by
  cases a <;> cases b <;> dsimp [OwnState.le, OwnState.join, OwnState.rank] <;> omega

theorem OwnState.join_lub {a b c : OwnState} (ha : a.le c) (hb : b.le c) : (a.join b).le c := by
  cases a <;> cases b <;> cases c <;>
    dsimp [OwnState.le, OwnState.join, OwnState.rank] at ha hb ⊢ <;> omega

inductive Val where
  | prim (tag : Nat)
  | obj (id : ObjId)
  deriving DecidableEq, Repr

abbrev RegFile := Reg → Val
abbrev RcTable := ObjId → Nat
abbrev HeapSlots := ObjId → List Val
abbrev AbsState := Reg → OwnState

def updateReg (regs : RegFile) (r : Reg) (v : Val) : RegFile :=
  fun r' => if r' = r then v else regs r'

def updateAbs (st : AbsState) (r : Reg) (s : OwnState) : AbsState :=
  fun r' => if r' = r then s else st r'

def updateRc (rc : RcTable) (id : ObjId) (n : Nat) : RcTable :=
  fun id' => if id' = id then n else rc id'

/-- Semantic meaning of each ownership lattice point on register `r`. -/
def ValidReg (rc : RcTable) (regs : RegFile) (heap : HeapSlots) (r : Reg) : OwnState → Prop
  | .primitive => ∀ id, regs r ≠ Val.obj id
  | .safe => ∀ id, regs r = Val.obj id → rc id = rcSaturated
  | .maybeUnique =>
      ∀ id, regs r = Val.obj id →
        rc id = rcSaturated ∨
          (rc id = 1 ∧ (∀ r', r' ≠ r → regs r' ≠ Val.obj id) ∧ (∀ o, Val.obj id ∉ heap o))

def HeapSaturated (rc : RcTable) (heap : HeapSlots) : Prop :=
  ∀ o id, Val.obj id ∈ heap o → rc id = rcSaturated

def ValidState (rc : RcTable) (regs : RegFile) (heap : HeapSlots) (st : AbsState) : Prop :=
  HeapSaturated rc heap ∧ ∀ r, ValidReg rc regs heap r (st r)

/-- Subtyping soundness: `Primitive ⊆ Safe ⊆ MaybeUnique`. -/
theorem validReg_mono {rc : RcTable} {regs : RegFile} {heap : HeapSlots} {r : Reg}
    {s₁ s₂ : OwnState} (hle : s₁.le s₂) (hv : ValidReg rc regs heap r s₁) :
    ValidReg rc regs heap r s₂ := by
  cases s₁ <;> cases s₂ <;> dsimp [OwnState.le, OwnState.rank] at hle
  · exact hv
  · intro id hobj; exfalso; exact hv id hobj
  · intro id hobj; exfalso; exact hv id hobj
  · omega
  · exact hv
  · intro id hobj; exact Or.inl (hv id hobj)
  · omega
  · omega
  · exact hv

/-- Control-flow & exception-handler join soundness. -/
theorem join_state_sound {rc : RcTable} {regs : RegFile} {heap : HeapSlots}
    {st₁ st₂ : AbsState} :
    (ValidState rc regs heap st₁ → ValidState rc regs heap (fun r => (st₁ r).join (st₂ r))) ∧
    (ValidState rc regs heap st₂ → ValidState rc regs heap (fun r => (st₁ r).join (st₂ r))) := by
  constructor
  · intro ⟨hheap, hregs⟩
    exact ⟨hheap, fun r => validReg_mono (OwnState.le_join_left (st₁ r) (st₂ r)) (hregs r)⟩
  · intro ⟨hheap, hregs⟩
    exact ⟨hheap, fun r => validReg_mono (OwnState.le_join_right (st₁ r) (st₂ r)) (hregs r)⟩

/-- Core runtime uniqueness guarantee: in any verified state, `rc(id) == 1` implies
    `r` is the sole register holding `id` and zero heap slots hold `id`. -/
theorem reuse_uniqueness_guarantee {rc : RcTable} {regs : RegFile} {heap : HeapSlots}
    {st : AbsState} (hv : ValidState rc regs heap st) {r : Reg} {id : ObjId}
    (hr : regs r = Val.obj id) (hrc : rc id = 1) :
    (∀ r', r' ≠ r → regs r' ≠ Val.obj id) ∧ (∀ o, Val.obj id ∉ heap o) := by
  have hreg := hv.2 r
  cases hst : st r <;> simp [hst, ValidReg] at hreg
  · exfalso; exact hreg id hr
  · have hsat := hreg id hr
    simp [rcSaturated] at hsat
    omega
  · rcases hreg id hr with hsat | ⟨_, huniqReg, huniqHeap⟩
    · simp [rcSaturated] at hsat; omega
    · exact ⟨huniqReg, huniqHeap⟩

/-- Soundness of `Opcode::MoveUnique dst, src` (`dst ≠ src`). -/
theorem move_unique_sound {rc : RcTable} {regs : RegFile} {heap : HeapSlots} {st : AbsState}
    (hv : ValidState rc regs heap st) {dst src : Reg} (hne : dst ≠ src) :
    ValidState rc
      (updateReg (updateReg regs dst (regs src)) src (Val.prim 0))
      heap
      (updateAbs (updateAbs st dst (st src)) src .primitive) := by
  rcases hv with ⟨hheap, hregs⟩
  have hdst_val : updateReg (updateReg regs dst (regs src)) src (Val.prim 0) dst = regs src := by
    simp [updateReg, hne]
  refine ⟨hheap, fun r => ?_⟩
  by_cases hrs : r = src
  · subst hrs
    simp [updateAbs, updateReg, ValidReg]
  · by_cases hrd : r = dst
    · subst hrd
      simp only [updateAbs, hrs, ↓reduceIte]
      have hsrc := hregs src
      cases hst : st src <;> simp only [hst, ValidReg, hdst_val] at hsrc ⊢
      · exact hsrc
      · exact hsrc
      · intro id hid
        rcases hsrc id hid with hsat | ⟨h1, hnoReg, hnoHeap⟩
        · exact Or.inl hsat
        · refine Or.inr ⟨h1, ?_, hnoHeap⟩
          intro r' hr'
          by_cases hr's : r' = src
          · simp [updateReg, hr's]
          · simp [updateReg, hr's, hr']
            exact hnoReg r' hr's
    · simp only [updateAbs, hrs, hrd, ↓reduceIte]
      have hr0_val : updateReg (updateReg regs dst (regs src)) src (Val.prim 0) r = regs r := by
        simp [updateReg, hrs, hrd]
      have hr0 := hregs r
      cases hst : st r <;> simp only [hst, ValidReg, hr0_val] at hr0 ⊢
      · exact hr0
      · exact hr0
      · intro id hid
        rcases hr0 id hid with hsat | ⟨h1, hnoReg, hnoHeap⟩
        · exact Or.inl hsat
        · refine Or.inr ⟨h1, ?_, hnoHeap⟩
          intro r' hr'
          by_cases hr's : r' = src
          · simp [updateReg, hr's]
          · by_cases hr'd : r' = dst
            · subst hr'd
              rw [hdst_val]
              exact hnoReg src (Ne.symm hrs)
            · simp [updateReg, hr's, hr'd]
              exact hnoReg r' hr'

/-- Soundness of `Opcode::EscapeReg r` (saturates `rc` to `255` and transitions `r` to `Safe`). -/
def escapeRc (rc : RcTable) (v : Val) : RcTable :=
  match v with
  | .prim _ => rc
  | .obj id => updateRc rc id rcSaturated

theorem escapeRc_preserves_saturated {rc : RcTable} {id : ObjId} (v : Val)
    (hsat : rc id = rcSaturated) : escapeRc rc v id = rcSaturated := by
  cases v with
  | prim _ => exact hsat
  | obj id_r =>
    unfold escapeRc updateRc
    by_cases h : id = id_r <;> simp [h, hsat]

theorem escape_reg_sound {rc : RcTable} {regs : RegFile} {heap : HeapSlots} {st : AbsState}
    (hv : ValidState rc regs heap st) (r : Reg) :
    ValidState (escapeRc rc (regs r)) regs heap (updateAbs st r .safe) := by
  rcases hv with ⟨hheap, hregs⟩
  refine ⟨?_, fun r' => ?_⟩
  · intro o id hin
    exact escapeRc_preserves_saturated (regs r) (hheap o id hin)
  · by_cases hrr : r' = r
    · subst hrr
      simp [updateAbs, ValidReg]
      intro id hid
      simp [escapeRc, hid, updateRc]
    · simp only [updateAbs, hrr, ↓reduceIte]
      have hr' := hregs r'
      cases hst : st r' <;> simp [hst, ValidReg] at hr' ⊢
      · exact hr'
      · intro id hid
        exact escapeRc_preserves_saturated (regs r) (hr' id hid)
      · intro id hid
        rcases hr' id hid with hsat | ⟨h1, hnoReg, hnoHeap⟩
        · exact Or.inl (escapeRc_preserves_saturated (regs r) hsat)
        · cases hrr_val : regs r with
          | prim _ =>
            simp [escapeRc]
            exact Or.inr ⟨h1, hnoReg, hnoHeap⟩
          | obj id_r =>
            unfold escapeRc updateRc
            by_cases heq : id = id_r
            · exact Or.inl (by simp [heq])
            · exact Or.inr ⟨by simp [heq, h1], hnoReg, hnoHeap⟩

/-! ## Part 3: `DropReuse` (`ReuseObjectLit`) Observational Equivalence -/

structure ObjRecord where
  shape : Nat
  slots : List Val
  isPrototype : Bool
  isWeakTarget : Bool
  deriving DecidableEq, Repr

abbrev ObjStore := ObjId → Option ObjRecord

def swapId (a b x : ObjId) : ObjId :=
  if x = a then b else if x = b then a else x

theorem swapId_involutive (a b x : ObjId) : swapId a b (swapId a b x) = x := by
  unfold swapId
  by_cases hxa : x = a
  · subst hxa; simp
  · by_cases hxb : x = b
    · subst hxb; simp [hxa]
    · simp [hxa, hxb]

def renameVal (π : ObjId → ObjId) : Val → Val
  | .prim t => .prim t
  | .obj id => .obj (π id)

def renameRecord (π : ObjId → ObjId) (rec : ObjRecord) : ObjRecord :=
  { rec with slots := rec.slots.map (renameVal π) }

/-- Observational isomorphism `(regs₁, store₁) ≈_π (regs₂, store₂)` up to `ObjId` renaming `π`. -/
def HeapIsomorphic (π : ObjId → ObjId) (regs₁ regs₂ : RegFile) (store₁ store₂ : ObjStore) : Prop :=
  (∀ x, π (π x) = x) ∧
  (∀ r, renameVal π (regs₁ r) = regs₂ r) ∧
  (∀ id, (store₁ id).map (renameRecord π) = store₂ (π id))

/-- Theorem 3: When `donor` uniquely owns `id` (no other register and no live object's slots
    reference `id` or `id_new`) and `id_new` is a fresh `ObjId`, mutating `id` in-place via
    `ReuseObjectLit` is isomorphic (under `swapId id id_new`) to dropping `id` (`none`) and
    allocating a fresh object at `id_new`! -/
theorem drop_reuse_observational_equivalence
    (regs : RegFile) (store : ObjStore)
    (dst donor : Reg) (id id_new : ObjId)
    (newShape : Nat) (fieldVals : List Val)
    (hdst_ne_donor : dst ≠ donor)
    (hfresh : store id_new = none)
    (hno_reg_id : ∀ r, r ≠ donor → regs r ≠ Val.obj id)
    (hno_reg_new : ∀ r, regs r ≠ Val.obj id_new)
    (hno_field_id : Val.obj id ∉ fieldVals ∧ Val.obj id_new ∉ fieldVals)
    (hno_slot_alias : ∀ o rec, o ≠ id → store o = some rec →
      Val.obj id ∉ rec.slots ∧ Val.obj id_new ∉ rec.slots) :
    let newRec : ObjRecord := {
      shape := newShape,
      slots := fieldVals,
      isPrototype := false,
      isWeakTarget := false
    }
    -- In-place reuse state (`ReuseObjectLit` fast path):
    let regsReuse := updateReg (updateReg regs donor (Val.prim 0)) dst (Val.obj id)
    let storeReuse : ObjStore := fun o => if o = id then some newRec else store o
    -- Fresh allocation + drop state (reference GC semantics):
    let regsAlloc := updateReg (updateReg regs donor (Val.prim 0)) dst (Val.obj id_new)
    let storeAlloc : ObjStore := fun o =>
      if o = id_new then some newRec else if o = id then none else store o
    HeapIsomorphic (swapId id id_new) regsReuse regsAlloc storeReuse storeAlloc := by
  intro newRec regsReuse storeReuse regsAlloc storeAlloc
  have map_unchanged : ∀ (vs : List Val),
      Val.obj id ∉ vs → Val.obj id_new ∉ vs →
      vs.map (renameVal (swapId id id_new)) = vs := by
    intro vs h1 h2
    induction vs with
    | nil => rfl
    | cons v tl ih =>
      simp only [List.mem_cons, not_or] at h1 h2
      simp only [List.map_cons]
      congr 1
      · cases v with
        | prim t => rfl
        | obj x =>
          have hne1 : x ≠ id := fun h => h1.1 (congrArg Val.obj h.symm)
          have hne2 : x ≠ id_new := fun h => h2.1 (congrArg Val.obj h.symm)
          simp [renameVal, swapId, hne1, hne2]
      · exact ih h1.2 h2.2
  refine ⟨swapId_involutive id id_new, ?_, ?_⟩
  · -- Register file isomorphism
    intro r
    by_cases hrd : r = dst
    · subst hrd
      simp [regsReuse, regsAlloc, updateReg, renameVal, swapId]
    · by_cases hrs : r = donor
      · subst hrs
        simp [regsReuse, regsAlloc, updateReg, hrd, renameVal]
      · simp [regsReuse, regsAlloc, updateReg, hrd, hrs]
        cases hv : regs r with
        | prim t => rfl
        | obj x =>
          have hx1 : x ≠ id := fun h => hno_reg_id r hrs (hv.trans (congrArg Val.obj h))
          have hx2 : x ≠ id_new := fun h => hno_reg_new r (hv.trans (congrArg Val.obj h))
          simp [renameVal, swapId, hx1, hx2]
  · -- Heap store isomorphism
    intro o
    by_cases ho1 : o = id
    · subst ho1
      simp [storeReuse, storeAlloc, swapId, renameRecord, newRec,
            map_unchanged fieldVals hno_field_id.1 hno_field_id.2]
    · by_cases ho2 : o = id_new
      · subst ho2
        have hne_symm : id ≠ o := Ne.symm ho1
        simp [storeReuse, storeAlloc, ho1, hne_symm, hfresh, swapId]
      · simp [storeReuse, storeAlloc, swapId, ho1, ho2]
        cases hso : store o with
        | none => rfl
        | some rec =>
          have ⟨hn1, hn2⟩ := hno_slot_alias o rec ho1 hso
          simp [Option.map, renameRecord, map_unchanged rec.slots hn1 hn2]

/-! ## Part 4: `mquickjs`-Style `ValueHeap::slide_compact` Correctness -/

structure LiveRange where
  start : Nat
  len : Nat
  deriving DecidableEq, Repr

/-- Sorted and pairwise non-overlapping live ranges starting at or after `bound`. -/
inductive SortedDisjointFrom : Nat → List LiveRange → Prop where
  | nil (b : Nat) : SortedDisjointFrom b []
  | cons {b : Nat} (r : LiveRange) (rs : List LiveRange)
      (hb : b ≤ r.start)
      (hrest : SortedDisjointFrom (r.start + r.len) rs) :
      SortedDisjointFrom b (r :: rs)

/-- Computes relocated ranges during leftward sliding compaction from `writePos`. -/
def slideRanges (writePos : Nat) : List LiveRange → List LiveRange
  | [] => []
  | r :: rs => { start := writePos, len := r.len } :: slideRanges (writePos + r.len) rs

def totalLiveLen : List LiveRange → Nat
  | [] => 0
  | r :: rs => r.len + totalLiveLen rs

/-- Contiguous zero-hole packing starting at `pos`: zero external fragmentation! -/
inductive ContiguousFrom : Nat → List LiveRange → Prop where
  | nil (pos : Nat) : ContiguousFrom pos []
  | cons (pos : Nat) (r : LiveRange) (rs : List LiveRange)
      (hstart : r.start = pos)
      (hrest : ContiguousFrom (pos + r.len) rs) :
      ContiguousFrom pos (r :: rs)

/-- Leftward-copy safety invariant: `writePos ≤ r.start` holds at every step! -/
inductive AllWriteLeRead : Nat → List LiveRange → Prop where
  | nil (w : Nat) : AllWriteLeRead w []
  | cons (w : Nat) (r : LiveRange) (rs : List LiveRange)
      (hle : w ≤ r.start)
      (hrest : AllWriteLeRead (w + r.len) rs) :
      AllWriteLeRead w (r :: rs)

theorem slide_write_le_read {writePos bound : Nat} {rs : List LiveRange}
    (hw : writePos ≤ bound) (hsd : SortedDisjointFrom bound rs) :
    AllWriteLeRead writePos rs := by
  induction hsd generalizing writePos with
  | nil _ => exact AllWriteLeRead.nil writePos
  | cons r tail hb _ ih =>
    have hle : writePos ≤ r.start := Nat.le_trans hw hb
    have hnext : writePos + r.len ≤ r.start + r.len := Nat.add_le_add_right hle r.len
    exact AllWriteLeRead.cons writePos r tail hle (ih hnext)

theorem slide_contiguous_zero_fragmentation (writePos : Nat) (rs : List LiveRange) :
    ContiguousFrom writePos (slideRanges writePos rs) := by
  induction rs generalizing writePos with
  | nil => exact ContiguousFrom.nil writePos
  | cons r tail ih =>
    exact ContiguousFrom.cons writePos { start := writePos, len := r.len }
      (slideRanges (writePos + r.len) tail) rfl (ih (writePos + r.len))

theorem slide_end_equals_total_live (rs : List LiveRange) :
    ∀ writePos, (slideRanges writePos rs).foldl (fun acc r => acc + r.len) writePos =
      writePos + totalLiveLen rs := by
  induction rs with
  | nil => intro writePos; simp [slideRanges, totalLiveLen]
  | cons r tail ih =>
    intro writePos
    simp [slideRanges, totalLiveLen, ih (writePos + r.len), Nat.add_assoc]

/-- Functional model of value-slice preservation across leftward sliding compaction. -/
def readSlice (mem : Nat → Val) (r : LiveRange) : List Val :=
  (List.range r.len).map (fun i => mem (r.start + i))

def copyLeftStep (mem : Nat → Val) (writePos : Nat) (r : LiveRange) : Nat → Val :=
  fun idx =>
    if writePos ≤ idx ∧ idx < writePos + r.len then
      mem (r.start + (idx - writePos))
    else
      mem idx

def slideMem (mem : Nat → Val) (writePos : Nat) : List LiveRange → (Nat → Val)
  | [] => mem
  | r :: rs => slideMem (copyLeftStep mem writePos r) (writePos + r.len) rs

theorem slideMem_preserves_prefix {mem : Nat → Val} {writePos : Nat} {rs : List LiveRange}
    {idx : Nat} (hidx : idx < writePos) :
    slideMem mem writePos rs idx = mem idx := by
  induction rs generalizing mem writePos with
  | nil => rfl
  | cons r tail ih =>
    have hidx' : idx < writePos + r.len := Nat.lt_of_lt_of_le hidx (Nat.le_add_right _ _)
    rw [slideMem, ih hidx']
    unfold copyLeftStep
    have hnot : ¬(writePos ≤ idx ∧ idx < writePos + r.len) := by omega
    simp [hnot]

theorem copyLeftStep_preserves_suffix {mem : Nat → Val} {writePos : Nat} {r : LiveRange}
    (hle : writePos ≤ r.start) {idx : Nat} (hidx : r.start + r.len ≤ idx) :
    copyLeftStep mem writePos r idx = mem idx := by
  unfold copyLeftStep
  have hnot : ¬(writePos ≤ idx ∧ idx < writePos + r.len) := by omega
  simp [hnot]

theorem readSlice_ext {m₁ m₂ : Nat → Val} {r : LiveRange}
    (h : ∀ i, i < r.len → m₁ (r.start + i) = m₂ (r.start + i)) :
    readSlice m₁ r = readSlice m₂ r := by
  unfold readSlice
  apply List.map_congr_left
  intro i hi
  rw [List.mem_range] at hi
  exact h i hi

/-- Theorem 4 (Main Compaction Value-Preservation Theorem):
    For any sorted, pairwise-disjoint list of live ranges `rs` and `writePos ≤ bound`,
    after in-place leftward sliding compaction `mem' = slideMem mem writePos rs`,
    every relocated range in `slideRanges writePos rs` contains the EXACT slice of
    values its original range held in `mem`! -/
theorem slideCompact_preserves_all_values {bound : Nat} {rs : List LiveRange}
    (hsd : SortedDisjointFrom bound rs) :
    ∀ (mem : Nat → Val) (writePos : Nat), writePos ≤ bound →
      (slideRanges writePos rs).map (readSlice (slideMem mem writePos rs)) =
        rs.map (readSlice mem) := by
  induction hsd with
  | nil _ =>
    intro mem writePos _
    rfl
  | @cons b r tail hb htail ih =>
    intro mem writePos hw
    have hle : writePos ≤ r.start := Nat.le_trans hw hb
    have hnext : writePos + r.len ≤ r.start + r.len := Nat.add_le_add_right hle r.len
    simp only [slideRanges, slideMem, List.map_cons]
    congr 1
    · -- Head range `[writePos .. writePos + r.len)` keeps `[r.start .. r.start + r.len)`
      unfold readSlice
      apply List.map_congr_left
      intro i hi
      rw [List.mem_range] at hi
      have hlt : writePos + i < writePos + r.len := Nat.add_lt_add_left hi writePos
      rw [slideMem_preserves_prefix hlt]
      unfold copyLeftStep
      have hin : writePos ≤ writePos + i ∧ writePos + i < writePos + r.len := by omega
      simp [hin]
    · -- Tail ranges are >= r.start + r.len, so `copyLeftStep` left their source values untouched!
      rw [ih (copyLeftStep mem writePos r) (writePos + r.len) hnext]
      have tail_ge : ∀ {b' : Nat} {xs : List LiveRange},
          SortedDisjointFrom b' xs → r.start + r.len ≤ b' →
          ∀ m₁ m₂ : Nat → Val, (∀ idx, r.start + r.len ≤ idx → m₁ idx = m₂ idx) →
          xs.map (readSlice m₁) = xs.map (readSlice m₂) := by
        intro b' xs hxs hge m₁ m₂ heq
        induction hxs with
        | nil _ => rfl
        | @cons b'' x xs' hbx _ ihx =>
          simp only [List.map_cons]
          congr 1
          · apply readSlice_ext
            intro i _
            apply heq
            omega
          · apply ihx
            omega
      exact tail_ge htail (Nat.le_refl _) (copyLeftStep mem writePos r) mem
        (fun idx hidx => copyLeftStep_preserves_suffix hle hidx)

/-! ## Part 5: Borrowed Parameters (`UniqueFrozen`, `BorrowedParam`, `BorrowedLocal`)
    & In-Place Spread Delta Reuse (`ReuseSpreadLit`) -/

inductive BorrowState where
  | primitive
  | safe
  | maybeUnique
  | uniqueFrozen
  | borrowedParam
  | borrowedLocal
  | poison
  deriving DecidableEq, Repr

abbrev BorrowAbsState := Reg → BorrowState

def updateBorrowAbs (st : BorrowAbsState) (r : Reg) (s : BorrowState) : BorrowAbsState :=
  fun r' => if r' = r then s else st r'

/-- Semantic meaning of each ownership/borrowing state on register `r`.
    Crucially:
    - `maybeUnique`: if `rc id = 1`, `r` is the SOLE register holding `id` (zero aliases
      in any other register or heap slot).
    - `uniqueFrozen`: if `rc id = 1`, zero heap slots hold `id`, and any aliasing register
      `r' ≠ r` MUST have state `borrowedLocal` (never another `maybeUnique` or `uniqueFrozen`).
    - `borrowedParam`: read-only external borrow from the caller; if `rc id = 1`, zero heap
      slots hold `id` and no local `maybeUnique` / `uniqueFrozen` register holds `id`.
    - `borrowedLocal`: read-only local borrow of a `uniqueFrozen` register; if `rc id = 1`,
      zero heap slots hold `id` and no `maybeUnique` register holds `id`. -/
def ValidBorrowReg (rc : RcTable) (regs : RegFile) (heap : HeapSlots) (st : BorrowAbsState)
    (r : Reg) : BorrowState → Prop
  | .primitive => ∀ id, regs r ≠ Val.obj id
  | .safe => ∀ id, regs r = Val.obj id → rc id = rcSaturated
  | .maybeUnique =>
      ∀ id, regs r = Val.obj id →
        rc id = rcSaturated ∨
          (rc id = 1 ∧ (∀ r', r' ≠ r → regs r' ≠ Val.obj id) ∧ (∀ o, Val.obj id ∉ heap o))
  | .uniqueFrozen =>
      ∀ id, regs r = Val.obj id →
        rc id = rcSaturated ∨
          (rc id = 1 ∧
            (∀ r', r' ≠ r → regs r' = Val.obj id → st r' = .borrowedLocal) ∧
            (∀ o, Val.obj id ∉ heap o))
  | .borrowedParam =>
      ∀ id, regs r = Val.obj id →
        rc id = rcSaturated ∨
          (rc id = 1 ∧
            (∀ r', st r' = .maybeUnique ∨ st r' = .uniqueFrozen → regs r' ≠ Val.obj id) ∧
            (∀ o, Val.obj id ∉ heap o))
  | .borrowedLocal =>
      ∀ id, regs r = Val.obj id →
        rc id = rcSaturated ∨
          (rc id = 1 ∧
            (∀ r', st r' = .maybeUnique → regs r' ≠ Val.obj id) ∧
            (∀ o, Val.obj id ∉ heap o))
  | .poison => True

def ValidBorrowState (rc : RcTable) (regs : RegFile) (heap : HeapSlots)
    (st : BorrowAbsState) : Prop :=
  HeapSaturated rc heap ∧ ∀ r, ValidBorrowReg rc regs heap st r (st r)

/-- Uniqueness still holds for every `maybeUnique` register in the extended borrowing lattice:
    neither `borrowedParam` nor `borrowedLocal` nor `uniqueFrozen` can alias it. -/
theorem borrow_maybeUnique_uniqueness {rc : RcTable} {regs : RegFile} {heap : HeapSlots}
    {st : BorrowAbsState} (hv : ValidBorrowState rc regs heap st) {r : Reg} {id : ObjId}
    (hst : st r = .maybeUnique) (hr : regs r = Val.obj id) (hrc : rc id = 1) :
    (∀ r', r' ≠ r → regs r' ≠ Val.obj id) ∧ (∀ o, Val.obj id ∉ heap o) := by
  have hreg := hv.2 r
  rw [hst] at hreg
  rcases hreg id hr with hsat | ⟨_, huniqReg, huniqHeap⟩
  · simp [rcSaturated] at hsat; omega
  · exact ⟨huniqReg, huniqHeap⟩

/-- Unfreezing theorem: once every `borrowedLocal` register has been cleared (e.g. after
    `CallPerceus` clears the call window or `LoadUndefined` ends `ToObject` destructuring),
    transitioning every `uniqueFrozen` register back to `maybeUnique` preserves
    `ValidBorrowState` and restores full zero-alias uniqueness! -/
def unfreezeAbs (st : BorrowAbsState) : BorrowAbsState :=
  fun r => if st r = .uniqueFrozen then .maybeUnique else st r

theorem unfreeze_sound {rc : RcTable} {regs : RegFile} {heap : HeapSlots}
    {st : BorrowAbsState} (hv : ValidBorrowState rc regs heap st)
    (hno_bl : ∀ r, st r ≠ .borrowedLocal) :
    ValidBorrowState rc regs heap (unfreezeAbs st) := by
  rcases hv with ⟨hheap, hregs⟩
  refine ⟨hheap, fun r => ?_⟩
  have hr := hregs r
  unfold unfreezeAbs
  cases hsr : st r <;> simp only [hsr, ↓reduceIte, ValidBorrowReg] at hr ⊢
  · exact hr
  · exact hr
  · exact hr
  · intro id hid
    rcases hr id hid with hsat | ⟨h1, honly_bl, hnoHeap⟩
    · exact Or.inl hsat
    · refine Or.inr ⟨h1, ?_, hnoHeap⟩
      intro r' hne hobj
      exact hno_bl r' (honly_bl r' hne hobj)
  · intro id hid
    rcases hr id hid with hsat | ⟨h1, hnoOwn, hnoHeap⟩
    · exact Or.inl hsat
    · refine Or.inr ⟨h1, ?_, hnoHeap⟩
      intro r' hown
      apply hnoOwn r'
      cases hsr' : st r' <;> simp [hsr'] at hown
      · exact Or.inl rfl
      · exact Or.inr rfl
  · exfalso; exact hno_bl r hsr
  · trivial

/-- Soundness of `Opcode::BorrowReg dst src` from a `maybeUnique` source (`dst ≠ src`):
    freezes `src` to `uniqueFrozen` and marks `dst` as `borrowedLocal`, preserving
    `ValidBorrowState` and statically preventing `step(s, s)` self-aliasing because
    `st' src = .uniqueFrozen ≠ .maybeUnique`. -/
theorem borrow_reg_from_unique_sound {rc : RcTable} {regs : RegFile} {heap : HeapSlots}
    {st : BorrowAbsState} (hv : ValidBorrowState rc regs heap st)
    {dst src : Reg} (hne : dst ≠ src)
    (hsrc_mu : st src = .maybeUnique)
    (hdst_safe : st dst = .primitive ∨ st dst = .safe) :
    let regs' := updateReg regs dst (regs src)
    let st' := updateBorrowAbs (updateBorrowAbs st src .uniqueFrozen) dst .borrowedLocal
    ValidBorrowState rc regs' heap st' ∧ st' src = .uniqueFrozen := by
  intro regs' st'
  have hst_src : st' src = .uniqueFrozen := by
    simp [st', updateBorrowAbs, Ne.symm hne]
  refine ⟨⟨hv.1, fun r => ?_⟩, hst_src⟩
  by_cases hrd : r = dst
  · subst hrd
    simp only [st', regs', updateBorrowAbs, updateReg, ↓reduceIte, ValidBorrowReg]
    intro id hid
    have hsrc := hv.2 src
    rw [hsrc_mu] at hsrc
    rcases hsrc id hid with hsat | ⟨h1, hnoReg, hnoHeap⟩
    · exact Or.inl hsat
    · refine Or.inr ⟨h1, ?_, hnoHeap⟩
      intro r' hmu
      have hr'_ne_dst : r' ≠ dst := by
        intro heq; subst heq; simp [updateBorrowAbs] at hmu
      have hr'_ne_src : r' ≠ src := by
        intro heq; subst heq; simp [updateBorrowAbs, Ne.symm hne] at hmu
      simp only [updateReg, hr'_ne_dst, ↓reduceIte]
      exact hnoReg r' hr'_ne_src
  · by_cases hrs : r = src
    · subst hrs
      simp only [st', regs', updateBorrowAbs, updateReg, hrd, ↓reduceIte, ValidBorrowReg]
      intro id hid
      have hsrc := hv.2 src
      rw [hsrc_mu] at hsrc
      rcases hsrc id hid with hsat | ⟨h1, hnoReg, hnoHeap⟩
      · exact Or.inl hsat
      · refine Or.inr ⟨h1, ?_, hnoHeap⟩
        intro r' hr'_ne_src hobj
        by_cases hr'd : r' = dst
        · subst hr'd; simp [updateBorrowAbs]
        · simp only [updateReg, hr'd, ↓reduceIte] at hobj
          exfalso; exact hnoReg r' hr'_ne_src hobj
    · have hr_val : regs' r = regs r := by simp [regs', updateReg, hrd]
      have hr_st : st' r = st r := by simp [st', updateBorrowAbs, hrd, hrs]
      have hr := hv.2 r
      rw [hr_st]
      cases hsr : st r <;> simp only [hsr, ValidBorrowReg, hr_val] at hr ⊢
      · exact hr
      · exact hr
      · intro id hid
        rcases hr id hid with hsat | ⟨h1, hnoReg, hnoHeap⟩
        · exact Or.inl hsat
        · refine Or.inr ⟨h1, ?_, hnoHeap⟩
          intro r' hr'
          by_cases hr'd : r' = dst
          · subst hr'd
            simp only [regs', updateReg, ↓reduceIte]
            exact hnoReg src (Ne.symm hrs)
          · simp only [regs', updateReg, hr'd, ↓reduceIte]
            exact hnoReg r' hr'
      · intro id hid
        rcases hr id hid with hsat | ⟨h1, honly_bl, hnoHeap⟩
        · exact Or.inl hsat
        · refine Or.inr ⟨h1, ?_, hnoHeap⟩
          intro r' hr' hobj
          by_cases hr'd : r' = dst
          · subst hr'd; simp [st', updateBorrowAbs]
          · simp only [regs', updateReg, hr'd, ↓reduceIte] at hobj
            have hbl := honly_bl r' hr' hobj
            have hr'_ne_src : r' ≠ src := by
              intro heq; subst heq; rw [hsrc_mu] at hbl; cases hbl
            simp [st', updateBorrowAbs, hr'd, hr'_ne_src, hbl]
      · intro id hid
        rcases hr id hid with hsat | ⟨h1, hnoOwn, hnoHeap⟩
        · exact Or.inl hsat
        · refine Or.inr ⟨h1, ?_, hnoHeap⟩
          intro r' hown
          have hr'd : r' ≠ dst := by
            intro heq; subst heq; simp [st', updateBorrowAbs] at hown
          simp only [regs', updateReg, hr'd, ↓reduceIte]
          apply hnoOwn r'
          by_cases hr's : r' = src
          · subst hr's; exact Or.inl hsrc_mu
          · simp only [st', updateBorrowAbs, hr'd, hr's, ↓reduceIte] at hown
            exact hown
      · intro id hid
        rcases hr id hid with hsat | ⟨h1, hnoMu, hnoHeap⟩
        · exact Or.inl hsat
        · refine Or.inr ⟨h1, ?_, hnoHeap⟩
          intro r' hmu
          have hr'd : r' ≠ dst := by
            intro heq; subst heq; simp [st', updateBorrowAbs] at hmu
          have hr's : r' ≠ src := by
            intro heq; subst heq; simp [st', updateBorrowAbs, Ne.symm hne] at hmu
          simp only [st', updateBorrowAbs, hr'd, hr's, ↓reduceIte] at hmu
          simp only [regs', updateReg, hr'd, ↓reduceIte]
          exact hnoMu r' hmu
      · trivial

/-- Theorem 5 (`ReuseSpreadLit` observational equivalence):
    When `donor` uniquely owns a plain data object `id` (`rc(id) == 1`, zero other
    register or heap-slot aliases) and `overrides` are evaluated before mutation (so
    none reference `id` or `id_new`), applying the delta overrides in-place on `id`
    is observationally isomorphic (under `swapId id id_new`) to shallow-copying `id`
    into a fresh `id_new`, applying the same overrides, and dropping `id`. -/
theorem spread_delta_reuse_observational_equivalence
    (regs : RegFile) (store : ObjStore)
    (dst donor : Reg) (id id_new : ObjId)
    (oldRec : ObjRecord) (updatedSlots : List Val) (newShape : Nat)
    (hdst_ne_donor : dst ≠ donor)
    (hfresh : store id_new = none)
    (hno_reg_id : ∀ r, r ≠ donor → regs r ≠ Val.obj id)
    (hno_reg_new : ∀ r, regs r ≠ Val.obj id_new)
    (hno_updated_id : Val.obj id ∉ updatedSlots ∧ Val.obj id_new ∉ updatedSlots)
    (hno_slot_alias : ∀ o rec, o ≠ id → store o = some rec →
      Val.obj id ∉ rec.slots ∧ Val.obj id_new ∉ rec.slots) :
    let finalRec : ObjRecord := {
      oldRec with
      shape := newShape,
      slots := updatedSlots,
      isPrototype := false,
      isWeakTarget := false
    }
    let regsReuse := updateReg (updateReg regs donor (Val.prim 0)) dst (Val.obj id)
    let storeReuse : ObjStore := fun o => if o = id then some finalRec else store o
    let regsCopy := updateReg (updateReg regs donor (Val.prim 0)) dst (Val.obj id_new)
    let storeCopy : ObjStore := fun o =>
      if o = id_new then some finalRec else if o = id then none else store o
    HeapIsomorphic (swapId id id_new) regsReuse regsCopy storeReuse storeCopy :=
  drop_reuse_observational_equivalence regs store dst donor id id_new newShape updatedSlots
    hdst_ne_donor hfresh hno_reg_id hno_reg_new hno_updated_id hno_slot_alias

end QuickJsOxide.Formal
