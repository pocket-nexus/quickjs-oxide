//! Direct `UnlinkedFunction` bytecode emitter (`StackFnBuilder`), JSX-to-IR expander,
//! `C5` `PackedStruct` literal key reorderer, and multi-module `FunctionTree` IR linker
//! (`docs/perceus-ui/design.md#d9-one-front-end-the-existing-one`,
//! `docs/perceus-ui/implementation.md#22-the-front-end`, `#6-runtime-kernel`).
//!
//! Produces `.oxc` bytecode directly through `lower_owned_script_into_with_reports`
//! and `encode_script` with **zero** TypeScript source-text generation or re-parsing.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

use crate::engine::api::error::Error;
use crate::engine::code::bytecode::{
    DynamicEnvironmentSource, EvalVariableSource, Instruction, PrivateNameSource, WithObjectSource,
};
use crate::engine::code::debug::DebugInfoMode;
use crate::engine::code::function::metadata::{
    ClosureSource, ClosureVariable, ClosureVariableKind, ClosureVariableName, ConstructorKind,
    DeclaredOwnership, EvalKind, FunctionKind as BytecodeFunctionKind, FunctionMetadata,
    PerceusFunctionReport, TsStructSchema, TsTypeHint,
};
use crate::engine::code::function::{
    UnlinkedConstant, UnlinkedFunction, UnlinkedFunctionDebug, UnlinkedVariableDefinition,
};
use crate::engine::compiler::flow::lowered_max_stack;
use crate::engine::compiler::lowering::lower_unlinked_tree;
use crate::engine::compiler::model::ir::function::{FunctionIr, FunctionTree};
use crate::engine::compiler::model::ir::{FunctionId, IrConstant, IrOp, SpannedIrOp};
use crate::engine::compiler::register::lower_owned_script_into_with_reports;
use crate::engine::compiler::ui::front_end::UiMarkKind;
use crate::engine::compiler::ui::jsx::{
    FrontEndJsxAttr, FrontEndJsxAttrValue, FrontEndJsxChild, FrontEndJsxNode,
};
use crate::engine::value::{JsString, PrimitiveValue};

/// Symbolic branch label inside [`StackFnBuilder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LabelId(usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpOp {
    Goto,
    IfFalse,
    IfTrue,
    Catch,
}

#[derive(Clone, Copy, Debug)]
struct PendingPatch {
    pc: usize,
    op: JumpOp,
    label: LabelId,
}

/// Safe, zero-text stack-bytecode builder producing [`UnlinkedFunction`] drafts directly.
#[derive(Debug)]
pub struct StackFnBuilder {
    name: Option<String>,
    code: Vec<Instruction>,
    constants: Vec<UnlinkedConstant>,
    string_pool: BTreeMap<String, u32>,
    atom_pool: BTreeMap<String, u32>,
    args: Vec<UnlinkedVariableDefinition>,
    locals: Vec<UnlinkedVariableDefinition>,
    closures: Vec<ClosureVariable>,
    parent_local_map: BTreeMap<u16, u16>,
    parent_closure_map: BTreeMap<u16, u16>,
    parent_global_map: BTreeMap<u16, u16>,
    root_global_map: BTreeMap<String, u16>,
    label_pcs: Vec<Option<u32>>,
    patches: Vec<PendingPatch>,
    ts_param_hints: [TsTypeHint; 8],
    ts_return_hint: TsTypeHint,
}

impl StackFnBuilder {
    #[must_use]
    pub fn new(name: Option<&str>) -> Self {
        Self {
            name: name.map(str::to_owned),
            code: Vec::new(),
            constants: Vec::new(),
            string_pool: BTreeMap::new(),
            atom_pool: BTreeMap::new(),
            args: Vec::new(),
            locals: Vec::new(),
            closures: Vec::new(),
            parent_local_map: BTreeMap::new(),
            parent_closure_map: BTreeMap::new(),
            parent_global_map: BTreeMap::new(),
            root_global_map: BTreeMap::new(),
            label_pcs: Vec::new(),
            patches: Vec::new(),
            ts_param_hints: [TsTypeHint::Unknown; 8],
            ts_return_hint: TsTypeHint::Unknown,
        }
    }

    pub fn set_return_hint(&mut self, hint: TsTypeHint) {
        self.ts_return_hint = hint;
    }

    pub fn add_param(&mut self, name: &str, hint: TsTypeHint) -> Result<u16, String> {
        let idx = u16::try_from(self.args.len()).map_err(|_| "too many parameters".to_owned())?;
        let js_name = JsString::try_from_utf8(name).map_err(|e| e.to_string())?;
        self.args
            .push(UnlinkedVariableDefinition::ordinary(Some(js_name)).with_ts_hint(hint));
        if usize::from(idx) < 8 {
            self.ts_param_hints[usize::from(idx)] = hint;
        }
        Ok(idx)
    }

    pub fn alloc_local(
        &mut self,
        _name: Option<&str>,
        is_lexical: bool,
        is_const: bool,
        hint: TsTypeHint,
    ) -> Result<u16, String> {
        let idx = u16::try_from(self.locals.len()).map_err(|_| "too many locals".to_owned())?;
        let def = if is_lexical {
            UnlinkedVariableDefinition::lexical(None, is_const).with_ts_hint(hint)
        } else {
            UnlinkedVariableDefinition::ordinary(None).with_ts_hint(hint)
        };
        self.locals.push(def);
        Ok(idx)
    }

    /// Intern a primitive string constant (used for string literals AND property/closure names).
    pub fn string_const(&mut self, value: &str) -> Result<u32, String> {
        if let Some(&idx) = self.string_pool.get(value) {
            return Ok(idx);
        }
        let js = JsString::try_from_utf8(value).map_err(|e| e.to_string())?;
        let c =
            UnlinkedConstant::primitive(PrimitiveValue::String(js)).map_err(|e| e.to_string())?;
        let idx =
            u32::try_from(self.constants.len()).map_err(|_| "constant pool overflow".to_owned())?;
        self.constants.push(c);
        self.string_pool.insert(value.to_owned(), idx);
        Ok(idx)
    }

    pub fn atom_string_const(&mut self, value: &str) -> Result<u32, String> {
        if let Some(&idx) = self.atom_pool.get(value) {
            return Ok(idx);
        }
        let js = JsString::try_from_utf8(value).map_err(|e| e.to_string())?;
        let c = UnlinkedConstant::atom_string(js);
        let idx =
            u32::try_from(self.constants.len()).map_err(|_| "constant pool overflow".to_owned())?;
        self.constants.push(c);
        self.atom_pool.insert(value.to_owned(), idx);
        Ok(idx)
    }

    pub fn number_const(&mut self, value: f64) -> Result<u32, String> {
        let c =
            UnlinkedConstant::primitive(PrimitiveValue::Float(value)).map_err(|e| e.to_string())?;
        let idx =
            u32::try_from(self.constants.len()).map_err(|_| "constant pool overflow".to_owned())?;
        self.constants.push(c);
        Ok(idx)
    }

    pub fn add_child(&mut self, child: UnlinkedFunction) -> Result<u32, String> {
        let idx =
            u32::try_from(self.constants.len()).map_err(|_| "constant pool overflow".to_owned())?;
        self.constants.push(UnlinkedConstant::child(child));
        Ok(idx)
    }

    pub fn add_raw_constant(&mut self, constant: UnlinkedConstant) -> Result<u32, String> {
        let idx =
            u32::try_from(self.constants.len()).map_err(|_| "constant pool overflow".to_owned())?;
        self.constants.push(constant);
        Ok(idx)
    }

    /// Return `true` if any emitted instruction in `self.code` reads local slot `local`.
    #[must_use]
    pub fn reads_local(&self, local: u16) -> bool {
        self.code.iter().any(|insn| {
            matches!(
                *insn,
                Instruction::GetLocal(l) | Instruction::GetLocalCheck(l) if l == local
            )
        })
    }

    /// Capture a local slot of the immediate parent function (`ClosureSource::ParentLocal`).
    pub fn capture_parent_local(
        &mut self,
        parent_local: u16,
        name: &str,
        is_lexical: bool,
        is_const: bool,
    ) -> Result<u16, String> {
        if let Some(&cv) = self.parent_local_map.get(&parent_local) {
            return Ok(cv);
        }
        let cv_name = if is_lexical {
            ClosureVariableName::Constant(self.string_const(name)?)
        } else {
            ClosureVariableName::None
        };
        let cv = u16::try_from(self.closures.len()).map_err(|_| "too many closures".to_owned())?;
        self.closures.push(ClosureVariable {
            source: ClosureSource::ParentLocal(parent_local),
            name: cv_name,
            is_lexical,
            is_const,
            kind: ClosureVariableKind::Normal,
        });
        self.parent_local_map.insert(parent_local, cv);
        Ok(cv)
    }

    /// Capture a closure slot of the immediate parent function (`ClosureSource::ParentClosure`).
    pub fn capture_parent_closure(
        &mut self,
        parent_closure: u16,
        name: &str,
        is_lexical: bool,
        is_const: bool,
    ) -> Result<u16, String> {
        if let Some(&cv) = self.parent_closure_map.get(&parent_closure) {
            return Ok(cv);
        }
        let cv_name = if is_lexical {
            ClosureVariableName::Constant(self.string_const(name)?)
        } else {
            ClosureVariableName::None
        };
        let cv = u16::try_from(self.closures.len()).map_err(|_| "too many closures".to_owned())?;
        self.closures.push(ClosureVariable {
            source: ClosureSource::ParentClosure(parent_closure),
            name: cv_name,
            is_lexical,
            is_const,
            kind: ClosureVariableKind::Normal,
        });
        self.parent_closure_map.insert(parent_closure, cv);
        Ok(cv)
    }

    /// Capture a global relay slot from the immediate parent function (`ClosureSource::ParentGlobal`).
    pub fn capture_parent_global(
        &mut self,
        parent_global_cv: u16,
        name: &str,
    ) -> Result<u16, String> {
        if let Some(&cv) = self.parent_global_map.get(&parent_global_cv) {
            return Ok(cv);
        }
        let name_const = self.string_const(name)?;
        let cv = u16::try_from(self.closures.len()).map_err(|_| "too many closures".to_owned())?;
        self.closures.push(ClosureVariable {
            source: ClosureSource::ParentGlobal(parent_global_cv),
            name: ClosureVariableName::Constant(name_const),
            is_lexical: false,
            is_const: false,
            kind: ClosureVariableKind::Normal,
        });
        self.parent_global_map.insert(parent_global_cv, cv);
        Ok(cv)
    }

    /// Capture a root script global binding (`ClosureSource::Global` — only valid on outer script root).
    pub fn capture_root_global(&mut self, name: &str) -> Result<u16, String> {
        if let Some(&cv) = self.root_global_map.get(name) {
            return Ok(cv);
        }
        let name_const = self.string_const(name)?;
        let cv = u16::try_from(self.closures.len()).map_err(|_| "too many closures".to_owned())?;
        self.closures.push(ClosureVariable {
            source: ClosureSource::Global,
            name: ClosureVariableName::Constant(name_const),
            is_lexical: false,
            is_const: false,
            kind: ClosureVariableKind::Normal,
        });
        self.root_global_map.insert(name.to_owned(), cv);
        Ok(cv)
    }

    #[inline]
    pub fn current_pc(&self) -> usize {
        self.code.len()
    }

    #[inline]
    pub fn emit(&mut self, insn: Instruction) {
        self.code.push(insn);
    }

    pub fn push_i32(&mut self, val: i32) {
        self.code.push(Instruction::PushI32(val));
    }

    pub fn push_f64(&mut self, val: f64) -> Result<(), String> {
        if val.fract() == 0.0
            && (val != 0.0 || !val.is_sign_negative())
            && val >= f64::from(i32::MIN)
            && val <= f64::from(i32::MAX)
        {
            self.code.push(Instruction::PushI32(val as i32));
        } else {
            let c = self.number_const(val)?;
            self.code.push(Instruction::PushConst(c));
        }
        Ok(())
    }

    pub fn push_bool(&mut self, val: bool) {
        self.code.push(if val {
            Instruction::PushTrue
        } else {
            Instruction::PushFalse
        });
    }

    pub fn push_str(&mut self, val: &str) -> Result<(), String> {
        let c = self.string_const(val)?;
        self.code.push(Instruction::PushConst(c));
        Ok(())
    }

    pub fn get_field(&mut self, field: &str) -> Result<(), String> {
        let c = self.string_const(field)?;
        self.code.push(Instruction::GetField(c));
        Ok(())
    }

    pub fn get_field2(&mut self, field: &str) -> Result<(), String> {
        let c = self.string_const(field)?;
        self.code.push(Instruction::GetField2(c));
        Ok(())
    }

    pub fn put_field(&mut self, field: &str) -> Result<(), String> {
        let c = self.string_const(field)?;
        self.code.push(Instruction::PutField(c));
        Ok(())
    }

    pub fn define_field(&mut self, field: &str) -> Result<(), String> {
        let c = self.string_const(field)?;
        self.code.push(Instruction::DefineField(c));
        Ok(())
    }

    pub fn new_label(&mut self) -> LabelId {
        let id = LabelId(self.label_pcs.len());
        self.label_pcs.push(None);
        id
    }

    pub fn bind_label(&mut self, label: LabelId) -> Result<(), String> {
        let pc = u32::try_from(self.code.len()).map_err(|_| "bytecode PC overflow".to_owned())?;
        self.label_pcs[label.0] = Some(pc);
        Ok(())
    }

    pub fn emit_jump(&mut self, op: JumpOp, label: LabelId) {
        let pc = self.code.len();
        let placeholder = match op {
            JumpOp::Goto => Instruction::Goto(0),
            JumpOp::IfFalse => Instruction::IfFalse(0),
            JumpOp::IfTrue => Instruction::IfTrue(0),
            JumpOp::Catch => Instruction::Catch(0),
        };
        self.code.push(placeholder);
        self.patches.push(PendingPatch { pc, op, label });
    }

    // ---- Perceus-qualified stack bytecode pattern helpers (`perceus.rs`) ----

    /// Emit `[...arr, elem]` matching `scan_linear_array_op_core` (`ReuseArrayOp::Push`).
    pub fn emit_reuse_array_push(
        &mut self,
        mut emit_arr: impl FnMut(&mut Self) -> Result<(), String>,
        mut emit_elem: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        self.emit(Instruction::ArrayFrom(0));
        self.emit(Instruction::PushI32(0));
        emit_arr(self)?;
        self.emit(Instruction::Append);
        emit_elem(self)?;
        self.emit(Instruction::DefineArrayEl);
        self.emit(Instruction::Inc);
        self.emit(Instruction::Drop);
        Ok(())
    }

    /// Emit `arr.slice(0, -1)` matching `scan_linear_array_op_core` (`ReuseArrayOp::Pop`).
    pub fn emit_reuse_array_pop(
        &mut self,
        mut emit_arr: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        emit_arr(self)?;
        self.get_field2("slice")?;
        self.emit(Instruction::PushI32(0));
        self.emit(Instruction::PushI32(-1));
        self.emit(Instruction::CallMethod(2));
        Ok(())
    }

    /// Emit `arr.slice(0, len)` matching `scan_linear_array_op_core` (`ReuseArrayOp::Truncate`).
    pub fn emit_reuse_array_truncate(
        &mut self,
        mut emit_arr: impl FnMut(&mut Self) -> Result<(), String>,
        mut emit_len: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        emit_arr(self)?;
        self.get_field2("slice")?;
        self.emit(Instruction::PushI32(0));
        emit_len(self)?;
        self.emit(Instruction::CallMethod(2));
        Ok(())
    }

    /// Emit `arr.toSpliced(idx, 0, val)` matching `scan_linear_array_op_core` (`ReuseArrayOp::Insert`).
    pub fn emit_reuse_array_insert(
        &mut self,
        mut emit_arr: impl FnMut(&mut Self) -> Result<(), String>,
        mut emit_idx: impl FnMut(&mut Self) -> Result<(), String>,
        mut emit_val: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        emit_arr(self)?;
        self.get_field2("toSpliced")?;
        emit_idx(self)?;
        self.emit(Instruction::PushI32(0));
        emit_val(self)?;
        self.emit(Instruction::CallMethod(3));
        Ok(())
    }

    /// Emit `arr.toSpliced(idx, 1)` matching `scan_linear_array_op_core` (`ReuseArrayOp::RemoveAt`).
    pub fn emit_reuse_array_remove_at(
        &mut self,
        mut emit_arr: impl FnMut(&mut Self) -> Result<(), String>,
        mut emit_idx: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        emit_arr(self)?;
        self.get_field2("toSpliced")?;
        emit_idx(self)?;
        self.emit(Instruction::PushI32(1));
        self.emit(Instruction::CallMethod(2));
        Ok(())
    }

    /// Emit `arr.with(idx, val)` matching `scan_array_with_core` (`ArrayWith`).
    pub fn emit_reuse_array_with(
        &mut self,
        mut emit_arr: impl FnMut(&mut Self) -> Result<(), String>,
        mut emit_idx: impl FnMut(&mut Self) -> Result<(), String>,
        mut emit_val: impl FnMut(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        emit_arr(self)?;
        self.get_field2("with")?;
        emit_idx(self)?;
        emit_val(self)?;
        self.emit(Instruction::CallMethod(2));
        Ok(())
    }

    /// Emit `arr.with(i, arr[j]).with(j, arr[i])` matching `scan_linear_array_op_core` (`ReuseArrayOp::Swap`).
    pub fn emit_reuse_array_swap(
        &mut self,
        mut emit_arr: impl FnMut(&mut Self) -> Result<(), String>,
        idx_i_insn: Instruction,
        idx_j_insn: Instruction,
    ) -> Result<(), String> {
        emit_arr(self)?;
        self.get_field2("with")?;
        self.emit(idx_i_insn.clone());
        emit_arr(self)?;
        self.emit(idx_j_insn.clone());
        self.emit(Instruction::GetArrayEl);
        self.emit(Instruction::CallMethod(2));
        self.get_field2("with")?;
        self.emit(idx_j_insn);
        emit_arr(self)?;
        self.emit(idx_i_insn);
        self.emit(Instruction::GetArrayEl);
        self.emit(Instruction::CallMethod(2));
        Ok(())
    }

    /// Eliminate hoisted or top-level function closures (`[FClosure(c), Put/InitLocal(L)]` or
    /// `[FClosure(c), SetName(_), Put/InitLocal(L)]`) in `self.code` whose binding `L` is never
    /// read in `self.code` and never captured (`ClosureSource::ParentLocal(L)`) by any live child
    /// function, plus dead side-effect-free module-local initializers, unused local slots,
    /// and unreferenced constants so production `.oxc` images pay zero size or cold-start cost
    /// for unused framework exports and tables.
    pub fn eliminate_dead_hoisted_functions(&mut self) {
        let code_len = self.code.len();
        if code_len < 2 || self.locals.is_empty() {
            return;
        }

        let mut jump_targets = vec![false; code_len + 1];
        for &opt_pc in &self.label_pcs {
            if let Some(t) = opt_pc
                && (t as usize) <= code_len
            {
                jump_targets[t as usize] = true;
            }
        }
        for patch in &self.patches {
            if patch.pc <= code_len {
                jump_targets[patch.pc] = true;
            }
        }
        for insn in &self.code {
            match *insn {
                Instruction::Goto(t)
                | Instruction::IfFalse(t)
                | Instruction::IfTrue(t)
                | Instruction::Catch(t)
                | Instruction::Gosub(t) => {
                    if (t as usize) <= code_len {
                        jump_targets[t as usize] = true;
                    }
                }
                _ => {}
            }
        }

        let local_touch_slot = |insn: &Instruction| -> Option<u16> {
            match *insn {
                Instruction::GetLocal(l)
                | Instruction::PutLocal(l)
                | Instruction::SetLocal(l)
                | Instruction::SetLocalUninitialized(l)
                | Instruction::GetLocalCheck(l)
                | Instruction::InitializeLocal(l)
                | Instruction::InitializeDerivedLocal(l)
                | Instruction::PutLocalCheck(l)
                | Instruction::SetLocalCheck(l)
                | Instruction::CloseLocal(l)
                | Instruction::InitializePrivateName(l)
                | Instruction::InitializePrivateMethod(l)
                | Instruction::InitializePrivateAccessor(l)
                | Instruction::ReturnDerived(l) => Some(l),
                Instruction::GetPrivateField(PrivateNameSource::Local(l))
                | Instruction::GetPrivateField2(PrivateNameSource::Local(l))
                | Instruction::PutPrivateField(PrivateNameSource::Local(l))
                | Instruction::DefinePrivateField(PrivateNameSource::Local(l))
                | Instruction::PrivateIn(PrivateNameSource::Local(l))
                | Instruction::DefineEvalVariable {
                    source: EvalVariableSource::Local(l),
                    ..
                }
                | Instruction::HasDynamicBinding {
                    source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                    ..
                }
                | Instruction::HasDynamicBinding {
                    source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                    ..
                }
                | Instruction::GetDynamicBinding {
                    source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                    ..
                }
                | Instruction::GetDynamicBinding {
                    source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                    ..
                }
                | Instruction::PutDynamicBinding {
                    source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                    ..
                }
                | Instruction::PutDynamicBinding {
                    source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                    ..
                }
                | Instruction::DeleteDynamicBinding {
                    source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                    ..
                }
                | Instruction::DeleteDynamicBinding {
                    source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                    ..
                }
                | Instruction::DynamicEnvironmentObject(DynamicEnvironmentSource::Eval(
                    EvalVariableSource::Local(l),
                ))
                | Instruction::DynamicEnvironmentObject(DynamicEnvironmentSource::With(
                    WithObjectSource::Local(l),
                )) => Some(l),
                _ => None,
            }
        };

        let is_store_local = |insn: &Instruction| -> Option<u16> {
            match *insn {
                Instruction::PutLocal(l)
                | Instruction::InitializeLocal(l)
                | Instruction::PutLocalCheck(l) => Some(l),
                _ => None,
            }
        };

        let is_pure_push1 = |insn: &Instruction| -> bool {
            matches!(
                *insn,
                Instruction::PushI32(_)
                    | Instruction::PushConst(_)
                    | Instruction::Undefined
                    | Instruction::Null
                    | Instruction::PushFalse
                    | Instruction::PushTrue
                    | Instruction::ArrayFrom(0)
                    | Instruction::Object
            )
        };

        let closure_global_name = |gcv: u16| -> Option<&JsString> {
            let cv = self.closures.get(usize::from(gcv))?;
            if !matches!(
                cv.source,
                ClosureSource::Global | ClosureSource::ParentGlobal(_)
            ) {
                return None;
            }
            let ClosureVariableName::Constant(nc) = cv.name else {
                return None;
            };
            match self.constants.get(nc as usize)?.as_primitive()? {
                PrimitiveValue::String(s) => Some(s),
                _ => None,
            }
        };

        let is_pure_ctor0_global = |gcv: u16| -> bool {
            closure_global_name(gcv).is_some_and(|s| {
                *s == JsString::from_static("Map")
                    || *s == JsString::from_static("Set")
                    || *s == JsString::from_static("Array")
            })
        };

        let is_pure_ctor1_global = |gcv: u16| -> bool {
            closure_global_name(gcv).is_some_and(|s| {
                *s == JsString::from_static("Int32Array")
                    || *s == JsString::from_static("Uint32Array")
                    || *s == JsString::from_static("Float64Array")
                    || *s == JsString::from_static("Float32Array")
                    || *s == JsString::from_static("Uint8Array")
                    || *s == JsString::from_static("Uint16Array")
                    || *s == JsString::from_static("Int16Array")
                    || *s == JsString::from_static("Int8Array")
                    || *s == JsString::from_static("Array")
            })
        };

        let is_symbol_global = |gcv: u16| -> bool {
            closure_global_name(gcv).is_some_and(|s| *s == JsString::from_static("Symbol"))
        };

        let no_jump_into = |start: usize, span: usize| -> bool {
            start + span <= code_len && !(start + 1..start + span).any(|i| jump_targets[i])
        };

        type LocalInitCand = (usize, u8, Option<u32>, Option<u16>);
        let num_locals = self.locals.len();
        // `(pc, span_len, optional_fclosure_const_idx, optional_dep_local)`
        let mut candidates_for_local: Vec<Vec<LocalInitCand>> = vec![Vec::new(); num_locals];
        let mut disqualified = vec![false; num_locals];
        let mut is_candidate_fclosure_pc = vec![false; code_len];

        let mut pc = 0usize;
        while pc < code_len {
            let mut matched_cand: Option<LocalInitCand> = None;
            if let Instruction::FClosure(c_idx) = self.code[pc] {
                if no_jump_into(pc, 2)
                    && let Some(l) = is_store_local(&self.code[pc + 1])
                    && usize::from(l) < num_locals
                {
                    matched_cand = Some((usize::from(l), 2, Some(c_idx), None));
                } else if no_jump_into(pc, 3)
                    && matches!(self.code[pc + 1], Instruction::SetName(_))
                    && let Some(l) = is_store_local(&self.code[pc + 2])
                    && usize::from(l) < num_locals
                {
                    matched_cand = Some((usize::from(l), 3, Some(c_idx), None));
                }
            } else if is_pure_push1(&self.code[pc]) {
                if no_jump_into(pc, 2)
                    && let Some(l) = is_store_local(&self.code[pc + 1])
                    && usize::from(l) < num_locals
                {
                    matched_cand = Some((usize::from(l), 2, None, None));
                } else if no_jump_into(pc, 3)
                    && matches!(
                        self.code[pc + 1],
                        Instruction::ArrayFrom(1) | Instruction::Neg | Instruction::BitNot
                    )
                    && let Some(l) = is_store_local(&self.code[pc + 2])
                    && usize::from(l) < num_locals
                {
                    matched_cand = Some((usize::from(l), 3, None, None));
                } else if no_jump_into(pc, 4)
                    && matches!(self.code[pc], Instruction::PushI32(_))
                    && matches!(self.code[pc + 1], Instruction::PushI32(_))
                    && matches!(
                        self.code[pc + 2],
                        Instruction::Shl
                            | Instruction::Sar
                            | Instruction::Shr
                            | Instruction::BitOr
                            | Instruction::BitAnd
                            | Instruction::BitXor
                            | Instruction::Add
                            | Instruction::Sub
                            | Instruction::Mul
                    )
                    && let Some(l) = is_store_local(&self.code[pc + 3])
                    && usize::from(l) < num_locals
                {
                    matched_cand = Some((usize::from(l), 4, None, None));
                }
            } else if let Instruction::GetVar(gcv) = self.code[pc] {
                if no_jump_into(pc, 4)
                    && is_pure_ctor0_global(gcv)
                    && matches!(self.code[pc + 1], Instruction::Dup)
                    && matches!(self.code[pc + 2], Instruction::Construct(0))
                    && let Some(l) = is_store_local(&self.code[pc + 3])
                    && usize::from(l) < num_locals
                {
                    matched_cand = Some((usize::from(l), 4, None, None));
                } else if no_jump_into(pc, 5)
                    && is_pure_ctor1_global(gcv)
                    && matches!(self.code[pc + 1], Instruction::Dup)
                    && matches!(self.code[pc + 3], Instruction::Construct(1))
                    && let Some(l) = is_store_local(&self.code[pc + 4])
                    && usize::from(l) < num_locals
                {
                    match self.code[pc + 2] {
                        Instruction::PushI32(n) if (0..=65536).contains(&n) => {
                            matched_cand = Some((usize::from(l), 5, None, None));
                        }
                        Instruction::GetLocal(dep_l) | Instruction::GetLocalCheck(dep_l)
                            if usize::from(dep_l) < num_locals && dep_l != l =>
                        {
                            matched_cand = Some((usize::from(l), 5, None, Some(dep_l)));
                        }
                        _ => {}
                    }
                } else if no_jump_into(pc, 5)
                    && is_symbol_global(gcv)
                    && let Instruction::GetField2(fc) = self.code[pc + 1]
                    && self
                        .constants
                        .get(fc as usize)
                        .and_then(UnlinkedConstant::as_primitive)
                        .is_some_and(|p| matches!(p, PrimitiveValue::String(s) if *s == JsString::from_static("for")))
                    && matches!(self.code[pc + 2], Instruction::PushConst(_))
                    && matches!(self.code[pc + 3], Instruction::CallMethod(1))
                    && let Some(l) = is_store_local(&self.code[pc + 4])
                    && usize::from(l) < num_locals
                {
                    matched_cand = Some((usize::from(l), 5, None, None));
                }
            }

            if let Some((li, span, fclosure_c, dep_l)) = matched_cand {
                if !disqualified[li] {
                    candidates_for_local[li].push((pc, span, fclosure_c, dep_l));
                    if fclosure_c.is_some() {
                        is_candidate_fclosure_pc[pc] = true;
                    }
                } else if let Some(dl) = dep_l {
                    disqualified[usize::from(dl)] = true;
                }
                pc += usize::from(span);
                continue;
            }

            if !matches!(
                self.code[pc],
                Instruction::SetLocalUninitialized(_) | Instruction::CloseLocal(_)
            ) && let Some(l) = local_touch_slot(&self.code[pc])
                && usize::from(l) < num_locals
            {
                disqualified[usize::from(l)] = true;
            }
            pc += 1;
        }

        // Propagate disqualification through `dep_l` edges and seed `live_const`
        let mut live_const = vec![false; self.constants.len()];
        let mut live_local_queue: Vec<usize> =
            (0..num_locals).filter(|&li| disqualified[li]).collect();
        while let Some(li) = live_local_queue.pop() {
            for (old_pc, _, fclosure_c, dep_l) in candidates_for_local[li].drain(..) {
                if let Some(cand_c) = fclosure_c {
                    is_candidate_fclosure_pc[old_pc] = false;
                    if (cand_c as usize) < live_const.len() {
                        live_const[cand_c as usize] = true;
                    }
                }
                if let Some(dl) = dep_l {
                    let dli = usize::from(dl);
                    if !disqualified[dli] {
                        disqualified[dli] = true;
                        live_local_queue.push(dli);
                    }
                }
            }
        }
        for (idx, insn) in self.code.iter().enumerate() {
            if let Instruction::FClosure(c_idx) = *insn
                && !is_candidate_fclosure_pc[idx]
                && (c_idx as usize) < live_const.len()
            {
                live_const[c_idx as usize] = true;
            }
        }

        // Fixpoint: any `ParentLocal(L)` captured by a live child function marks `L` (and its child constants & dep locals) live!
        let mut scanned_const = vec![false; self.constants.len()];
        loop {
            let mut progressed = false;
            for c_i in 0..self.constants.len() {
                if !live_const[c_i] || scanned_const[c_i] {
                    continue;
                }
                scanned_const[c_i] = true;
                if let Some(child) = self.constants[c_i].as_child() {
                    for cv in child.closure_variables() {
                        if let ClosureSource::ParentLocal(l) = cv.source
                            && usize::from(l) < num_locals
                        {
                            let li = usize::from(l);
                            if !disqualified[li] {
                                disqualified[li] = true;
                                live_local_queue.push(li);
                            }
                        }
                    }
                }
            }
            while let Some(li) = live_local_queue.pop() {
                for (cand_pc, _, cand_c_opt, dep_l) in candidates_for_local[li].drain(..) {
                    if let Some(cand_c) = cand_c_opt {
                        is_candidate_fclosure_pc[cand_pc] = false;
                        if (cand_c as usize) < live_const.len() && !live_const[cand_c as usize] {
                            live_const[cand_c as usize] = true;
                            progressed = true;
                        }
                    }
                    if let Some(dl) = dep_l {
                        let dli = usize::from(dl);
                        if !disqualified[dli] {
                            disqualified[dli] = true;
                            live_local_queue.push(dli);
                        }
                    }
                }
            }
            if !progressed {
                break;
            }
        }

        // Compact out all remaining dead candidates (plus any TDZ/CloseLocal instructions for those dead locals)
        // and relocate jump/patch targets so `__pui_bundle` carries zero dead initialization instructions!
        let mut remove_insn = vec![false; code_len];
        let mut dead_local = vec![false; num_locals];
        let mut any_removed = false;
        for (li, cands) in candidates_for_local.into_iter().enumerate() {
            if !disqualified[li] && !cands.is_empty() {
                dead_local[li] = true;
                for (cand_pc, span_len, _, _) in cands {
                    for k in 0..usize::from(span_len) {
                        remove_insn[cand_pc + k] = true;
                        any_removed = true;
                    }
                }
            }
        }
        for (li, &disq) in disqualified.iter().enumerate() {
            if !disq {
                dead_local[li] = true;
            }
        }
        for (pc, insn) in self.code.iter().enumerate() {
            if let Instruction::SetLocalUninitialized(l) | Instruction::CloseLocal(l) = *insn
                && usize::from(l) < num_locals
                && dead_local[usize::from(l)]
            {
                remove_insn[pc] = true;
                any_removed = true;
            }
        }
        if any_removed {
            let mut old_to_new = vec![0u32; code_len + 1];
            let mut new_pc = 0u32;
            for (pc, &rem) in remove_insn.iter().enumerate() {
                old_to_new[pc] = new_pc;
                if !rem {
                    new_pc += 1;
                }
            }
            old_to_new[code_len] = new_pc;

            for opt_pc in &mut self.label_pcs {
                if let Some(t) = opt_pc
                    && (*t as usize) <= code_len
                {
                    *t = old_to_new[*t as usize];
                }
            }
            for patch in &mut self.patches {
                if patch.pc <= code_len {
                    patch.pc = old_to_new[patch.pc] as usize;
                }
            }

            let mut compacted = Vec::with_capacity(new_pc as usize);
            for (pc, insn) in self.code.drain(..).enumerate() {
                if remove_insn[pc] {
                    continue;
                }
                let mapped = match insn {
                    Instruction::Goto(t) if (t as usize) <= code_len => {
                        Instruction::Goto(old_to_new[t as usize])
                    }
                    Instruction::IfFalse(t) if (t as usize) <= code_len => {
                        Instruction::IfFalse(old_to_new[t as usize])
                    }
                    Instruction::IfTrue(t) if (t as usize) <= code_len => {
                        Instruction::IfTrue(old_to_new[t as usize])
                    }
                    Instruction::Catch(t) if (t as usize) <= code_len => {
                        Instruction::Catch(old_to_new[t as usize])
                    }
                    Instruction::Gosub(t) if (t as usize) <= code_len => {
                        Instruction::Gosub(old_to_new[t as usize])
                    }
                    other => other,
                };
                compacted.push(mapped);
            }
            self.code = compacted;
        }

        // Compact unreferenced constants (dead child functions, dead strings, dead numbers) out of `self.constants`.
        let mut keep_const = vec![false; self.constants.len()];
        let mut mark_const = |c: u32| {
            if (c as usize) < keep_const.len() {
                keep_const[c as usize] = true;
            }
        };
        for insn in &self.code {
            match *insn {
                Instruction::PushConst(c)
                | Instruction::FClosure(c)
                | Instruction::RegExp(c)
                | Instruction::SetName(c)
                | Instruction::ThrowReadOnly(c)
                | Instruction::ThrowRedeclaration(c)
                | Instruction::DefineEvalVariable { name: c, .. }
                | Instruction::HasDynamicBinding { name: c, .. }
                | Instruction::GetDynamicBinding { name: c, .. }
                | Instruction::PutDynamicBinding { name: c, .. }
                | Instruction::DeleteDynamicBinding { name: c, .. }
                | Instruction::GetRefValue(c)
                | Instruction::GetRefValueUndef(c)
                | Instruction::PutRefValue(c)
                | Instruction::GetField(c)
                | Instruction::GetField2(c)
                | Instruction::PutField(c)
                | Instruction::DefineField(c)
                | Instruction::DefineMethod { key: c, .. }
                | Instruction::DefineClass { name: c, .. } => mark_const(c),
                _ => {}
            }
        }
        for cv in &self.closures {
            if let ClosureVariableName::Constant(c) = cv.name {
                mark_const(c);
            }
        }
        if keep_const.contains(&false) {
            let mut old_const_to_new = vec![0u32; self.constants.len()];
            let mut new_constants = Vec::with_capacity(self.constants.len());
            for (old_idx, c) in self.constants.drain(..).enumerate() {
                if keep_const[old_idx] {
                    old_const_to_new[old_idx] = new_constants.len() as u32;
                    new_constants.push(c);
                }
            }
            self.constants = new_constants;
            self.string_pool.clear();
            self.atom_pool.clear();
            for insn in &mut self.code {
                match insn {
                    Instruction::PushConst(c)
                    | Instruction::FClosure(c)
                    | Instruction::RegExp(c)
                    | Instruction::SetName(c)
                    | Instruction::ThrowReadOnly(c)
                    | Instruction::ThrowRedeclaration(c)
                    | Instruction::DefineEvalVariable { name: c, .. }
                    | Instruction::HasDynamicBinding { name: c, .. }
                    | Instruction::GetDynamicBinding { name: c, .. }
                    | Instruction::PutDynamicBinding { name: c, .. }
                    | Instruction::DeleteDynamicBinding { name: c, .. }
                    | Instruction::GetRefValue(c)
                    | Instruction::GetRefValueUndef(c)
                    | Instruction::PutRefValue(c)
                    | Instruction::GetField(c)
                    | Instruction::GetField2(c)
                    | Instruction::PutField(c)
                    | Instruction::DefineField(c)
                    | Instruction::DefineMethod { key: c, .. }
                    | Instruction::DefineClass { name: c, .. } => {
                        *c = old_const_to_new[*c as usize];
                    }
                    _ => {}
                }
            }
            for cv in &mut self.closures {
                if let ClosureVariableName::Constant(c) = &mut cv.name {
                    *c = old_const_to_new[*c as usize];
                }
            }
        }

        // Compact unreferenced local slots out of `self.locals` so dead module bindings do not bloat register windows.
        let mut keep_local = vec![false; self.locals.len()];
        for insn in &self.code {
            if let Some(l) = local_touch_slot(insn)
                && usize::from(l) < keep_local.len()
            {
                keep_local[usize::from(l)] = true;
            }
        }
        for c in &self.constants {
            if let Some(child) = c.as_child() {
                for cv in child.closure_variables() {
                    if let ClosureSource::ParentLocal(l) = cv.source
                        && usize::from(l) < keep_local.len()
                    {
                        keep_local[usize::from(l)] = true;
                    }
                }
            }
        }
        if keep_local.contains(&false) {
            let mut old_loc_to_new = vec![0u16; self.locals.len()];
            let mut new_locals = Vec::with_capacity(self.locals.len());
            for (old_idx, def) in self.locals.drain(..).enumerate() {
                if keep_local[old_idx] {
                    old_loc_to_new[old_idx] = new_locals.len() as u16;
                    new_locals.push(def);
                }
            }
            self.locals = new_locals;
            for insn in &mut self.code {
                match insn {
                    Instruction::GetLocal(l)
                    | Instruction::PutLocal(l)
                    | Instruction::SetLocal(l)
                    | Instruction::SetLocalUninitialized(l)
                    | Instruction::GetLocalCheck(l)
                    | Instruction::InitializeLocal(l)
                    | Instruction::InitializeDerivedLocal(l)
                    | Instruction::PutLocalCheck(l)
                    | Instruction::SetLocalCheck(l)
                    | Instruction::CloseLocal(l)
                    | Instruction::InitializePrivateName(l)
                    | Instruction::InitializePrivateMethod(l)
                    | Instruction::InitializePrivateAccessor(l)
                    | Instruction::ReturnDerived(l)
                    | Instruction::GetPrivateField(PrivateNameSource::Local(l))
                    | Instruction::GetPrivateField2(PrivateNameSource::Local(l))
                    | Instruction::PutPrivateField(PrivateNameSource::Local(l))
                    | Instruction::DefinePrivateField(PrivateNameSource::Local(l))
                    | Instruction::PrivateIn(PrivateNameSource::Local(l))
                    | Instruction::DefineEvalVariable {
                        source: EvalVariableSource::Local(l),
                        ..
                    }
                    | Instruction::HasDynamicBinding {
                        source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                        ..
                    }
                    | Instruction::HasDynamicBinding {
                        source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                        ..
                    }
                    | Instruction::GetDynamicBinding {
                        source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                        ..
                    }
                    | Instruction::GetDynamicBinding {
                        source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                        ..
                    }
                    | Instruction::PutDynamicBinding {
                        source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                        ..
                    }
                    | Instruction::PutDynamicBinding {
                        source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                        ..
                    }
                    | Instruction::DeleteDynamicBinding {
                        source: DynamicEnvironmentSource::Eval(EvalVariableSource::Local(l)),
                        ..
                    }
                    | Instruction::DeleteDynamicBinding {
                        source: DynamicEnvironmentSource::With(WithObjectSource::Local(l)),
                        ..
                    }
                    | Instruction::DynamicEnvironmentObject(DynamicEnvironmentSource::Eval(
                        EvalVariableSource::Local(l),
                    ))
                    | Instruction::DynamicEnvironmentObject(DynamicEnvironmentSource::With(
                        WithObjectSource::Local(l),
                    )) => {
                        *l = old_loc_to_new[usize::from(*l)];
                    }
                    _ => {}
                }
            }
            for c in &mut self.constants {
                if let Some(child) = c.as_child_mut() {
                    for cv in child.closure_variables_mut() {
                        if let ClosureSource::ParentLocal(l) = &mut cv.source {
                            *l = old_loc_to_new[usize::from(*l)];
                        }
                    }
                }
            }
        }
    }

    /// Finalize into a verified [`UnlinkedFunction`] with exact `max_stack`.
    pub fn finish(
        mut self,
        filename: &str,
        ts_schemas: Option<Rc<[TsStructSchema]>>,
    ) -> Result<UnlinkedFunction, String> {
        for patch in &self.patches {
            let target = self.label_pcs[patch.label.0]
                .ok_or_else(|| format!("unbound label {:?} in {:?}", patch.label, self.name))?;
            self.code[patch.pc] = match patch.op {
                JumpOp::Goto => Instruction::Goto(target),
                JumpOp::IfFalse => Instruction::IfFalse(target),
                JumpOp::IfTrue => Instruction::IfTrue(target),
                JumpOp::Catch => Instruction::Catch(target),
            };
        }
        let max_stack = lowered_max_stack(&self.code)
            .map_err(|e| format!("bytecode stack verification failed in {:?}: {e}", self.name))?;
        let arg_count =
            u16::try_from(self.args.len()).map_err(|_| "too many arguments".to_owned())?;
        let local_count =
            u16::try_from(self.locals.len()).map_err(|_| "too many locals".to_owned())?;
        let closure_count =
            u16::try_from(self.closures.len()).map_err(|_| "too many closures".to_owned())?;

        let metadata = FunctionMetadata {
            argument_count: arg_count,
            defined_argument_count: arg_count,
            rest_parameter: None,
            rest_pattern_start: None,
            parameter_environment_local_count: 0,
            pattern_argument_count: 0,
            parameter_pattern_end: None,
            local_count,
            function_name_local: None,
            derived_this_local: None,
            active_function_local: None,
            eval_variable_object_local: None,
            closure_count,
            max_stack,
            strict: true,
            strip_variable_debug: true,
            is_module: false,
            super_call_allowed: false,
            super_allowed: false,
            arguments_forbidden: false,
            needs_home_object: false,
            eval_kind: EvalKind::None,
            function_kind: BytecodeFunctionKind::Normal,
            has_prototype: false,
            constructor_kind: ConstructorKind::None,
            class_initializer_kind: None,
            class_private_brand: false,
            ts_param_hints: self.ts_param_hints,
            ts_return_hint: self.ts_return_hint,
        };

        let func_name = self
            .name
            .as_deref()
            .map(JsString::try_from_utf8)
            .transpose()
            .map_err(|e| e.to_string())?;
        let debug = UnlinkedFunctionDebug {
            filename: JsString::try_from_utf8(filename).map_err(|e| e.to_string())?,
            pc2line: None,
            source: None,
        };

        Ok(UnlinkedFunction::new(
            self.code,
            self.constants,
            metadata,
            self.args,
            self.locals,
            self.closures,
        )
        .with_name(func_name)
        .with_ts_schemas(ts_schemas)
        .with_debug(debug))
    }

    pub fn append_relocated_code(
        &mut self,
        slice: &[Instruction],
        src_pc_base: usize,
        const_base: u32,
        local_base: u16,
        map_closure: &dyn Fn(u16) -> Result<ClosureMapping, String>,
    ) -> Result<(), String> {
        let dst_pc_base = self.code.len();
        for insn in slice {
            let mapped = relocate_module_instruction(
                insn,
                src_pc_base,
                dst_pc_base,
                const_base,
                local_base,
                map_closure,
            )?;
            self.code.push(mapped);
        }
        Ok(())
    }
}

/// How a module root's `ClosureVariable` maps into `bundle_fn`.
#[derive(Clone, Copy, Debug)]
pub enum ClosureMapping {
    /// Linked top-level module binding or import stored in `bundle_fn` local `local`.
    BundleLocal { local: u16, is_lexical: bool },
    /// Global identifier relayed via `bundle_fn` global closure index `global_cv`.
    BundleGlobal(u16),
}

fn relocate_module_instruction(
    insn: &Instruction,
    src_pc_base: usize,
    dst_pc_base: usize,
    const_base: u32,
    local_base: u16,
    map_closure: &dyn Fn(u16) -> Result<ClosureMapping, String>,
) -> Result<Instruction, String> {
    let map_pc = |t: u32| -> Result<u32, String> {
        let rel = (t as isize) - (src_pc_base as isize);
        let next = (dst_pc_base as isize) + rel;
        u32::try_from(next).map_err(|_| format!("negative or overflowed relocated PC {next}"))
    };
    let map_local = |l: u16| -> Result<u16, String> {
        local_base
            .checked_add(l)
            .ok_or_else(|| "bundle local slot overflow".to_owned())
    };
    let map_const = |c: u32| -> Result<u32, String> {
        const_base
            .checked_add(c)
            .ok_or_else(|| "bundle constant pool overflow".to_owned())
    };

    Ok(match *insn {
        // Constant-pool instructions
        Instruction::PushConst(c) => Instruction::PushConst(map_const(c)?),
        Instruction::FClosure(c) => Instruction::FClosure(map_const(c)?),
        Instruction::RegExp(c) => Instruction::RegExp(map_const(c)?),
        Instruction::SetName(c) => Instruction::SetName(map_const(c)?),
        Instruction::ThrowReadOnly(c) => Instruction::ThrowReadOnly(map_const(c)?),
        Instruction::ThrowRedeclaration(c) => Instruction::ThrowRedeclaration(map_const(c)?),
        Instruction::GetRefValue(c) => Instruction::GetRefValue(map_const(c)?),
        Instruction::GetRefValueUndef(c) => Instruction::GetRefValueUndef(map_const(c)?),
        Instruction::PutRefValue(c) => Instruction::PutRefValue(map_const(c)?),
        Instruction::GetField(c) => Instruction::GetField(map_const(c)?),
        Instruction::GetField2(c) => Instruction::GetField2(map_const(c)?),
        Instruction::PutField(c) => Instruction::PutField(map_const(c)?),
        Instruction::DefineField(c) => Instruction::DefineField(map_const(c)?),
        Instruction::DefineMethod {
            key,
            kind,
            enumerable,
        } => Instruction::DefineMethod {
            key: map_const(key)?,
            kind,
            enumerable,
        },
        Instruction::DefineClass { name, has_heritage } => Instruction::DefineClass {
            name: map_const(name)?,
            has_heritage,
        },

        // Local-slot instructions
        Instruction::GetLocal(l) => Instruction::GetLocal(map_local(l)?),
        Instruction::PutLocal(l) => Instruction::PutLocal(map_local(l)?),
        Instruction::SetLocal(l) => Instruction::SetLocal(map_local(l)?),
        Instruction::SetLocalUninitialized(l) => Instruction::SetLocalUninitialized(map_local(l)?),
        Instruction::GetLocalCheck(l) => Instruction::GetLocalCheck(map_local(l)?),
        Instruction::InitializeLocal(l) => Instruction::InitializeLocal(map_local(l)?),
        Instruction::InitializeDerivedLocal(l) => {
            Instruction::InitializeDerivedLocal(map_local(l)?)
        }
        Instruction::PutLocalCheck(l) => Instruction::PutLocalCheck(map_local(l)?),
        Instruction::SetLocalCheck(l) => Instruction::SetLocalCheck(map_local(l)?),
        Instruction::CloseLocal(l) => Instruction::CloseLocal(map_local(l)?),
        Instruction::InitializePrivateName(l) => Instruction::InitializePrivateName(map_local(l)?),
        Instruction::InitializePrivateMethod(l) => {
            Instruction::InitializePrivateMethod(map_local(l)?)
        }
        Instruction::InitializePrivateAccessor(l) => {
            Instruction::InitializePrivateAccessor(map_local(l)?)
        }
        Instruction::ReturnDerived(l) => Instruction::ReturnDerived(map_local(l)?),

        // Closure-slot instructions (module bindings -> `bundle_fn` locals; globals -> `bundle_fn` globals)
        Instruction::GetVarRef(cv) => match map_closure(cv)? {
            ClosureMapping::BundleLocal { local, is_lexical } => {
                if is_lexical {
                    Instruction::GetLocalCheck(local)
                } else {
                    Instruction::GetLocal(local)
                }
            }
            ClosureMapping::BundleGlobal(g) => Instruction::GetVar(g),
        },
        Instruction::GetVarRefCheck(cv) => match map_closure(cv)? {
            ClosureMapping::BundleLocal { local, .. } => Instruction::GetLocalCheck(local),
            ClosureMapping::BundleGlobal(g) => Instruction::GetVar(g),
        },
        Instruction::PutVarRef(cv) => match map_closure(cv)? {
            ClosureMapping::BundleLocal { local, .. } => Instruction::PutLocal(local),
            ClosureMapping::BundleGlobal(g) => Instruction::PutVar(g),
        },
        Instruction::SetVarRef(cv) => match map_closure(cv)? {
            ClosureMapping::BundleLocal { local, .. } => Instruction::SetLocal(local),
            ClosureMapping::BundleGlobal(_) => {
                return Err("unexpected SetVarRef on global closure".to_owned());
            }
        },
        Instruction::PutVarRefCheck(cv) => match map_closure(cv)? {
            ClosureMapping::BundleLocal { local, .. } => Instruction::PutLocalCheck(local),
            ClosureMapping::BundleGlobal(g) => Instruction::PutVar(g),
        },
        Instruction::InitializeVarRef(cv) | Instruction::InitializeModuleImportCollision(cv) => {
            match map_closure(cv)? {
                ClosureMapping::BundleLocal { local, .. } => Instruction::InitializeLocal(local),
                ClosureMapping::BundleGlobal(g) => Instruction::PutVarInit(g),
            }
        }
        Instruction::GetVar(cv) => match map_closure(cv)? {
            ClosureMapping::BundleGlobal(g) => Instruction::GetVar(g),
            ClosureMapping::BundleLocal { local, .. } => Instruction::GetLocal(local),
        },
        Instruction::GetVarUndef(cv) => match map_closure(cv)? {
            ClosureMapping::BundleGlobal(g) => Instruction::GetVarUndef(g),
            ClosureMapping::BundleLocal { local, .. } => Instruction::GetLocal(local),
        },
        Instruction::DeleteVar(cv) => match map_closure(cv)? {
            ClosureMapping::BundleGlobal(g) => Instruction::DeleteVar(g),
            ClosureMapping::BundleLocal { .. } => Instruction::PushFalse,
        },
        Instruction::PutVar(cv) => match map_closure(cv)? {
            ClosureMapping::BundleGlobal(g) => Instruction::PutVar(g),
            ClosureMapping::BundleLocal { local, .. } => Instruction::PutLocal(local),
        },
        Instruction::PutVarInit(cv) => match map_closure(cv)? {
            ClosureMapping::BundleGlobal(g) => Instruction::PutVarInit(g),
            ClosureMapping::BundleLocal { local, .. } => Instruction::InitializeLocal(local),
        },
        Instruction::GlobalReference(cv) => match map_closure(cv)? {
            ClosureMapping::BundleGlobal(g) => Instruction::GlobalReference(g),
            ClosureMapping::BundleLocal { .. } => {
                return Err("unexpected GlobalReference on module local".to_owned());
            }
        },

        // Control-flow jump targets
        Instruction::IfFalse(t) => Instruction::IfFalse(map_pc(t)?),
        Instruction::IfTrue(t) => Instruction::IfTrue(map_pc(t)?),
        Instruction::Goto(t) => Instruction::Goto(map_pc(t)?),
        Instruction::Catch(t) => Instruction::Catch(map_pc(t)?),
        Instruction::Gosub(t) => Instruction::Gosub(map_pc(t)?),

        // All other instructions carry no constant, local, closure, or PC operand
        ref other => other.clone(),
    })
}

/// Recursively attach `ts_schemas` and normalize `debug.filename` on `func` and all child functions
/// (required by `oxide_core::bytecode::image::encode_script`, which enforces single-image `filename`).
pub fn attach_schemas_recursively(
    func: &mut UnlinkedFunction,
    filename: &JsString,
    schemas: &Option<Rc<[TsStructSchema]>>,
) {
    func.set_debug_filename(filename.clone());
    for c in func.constants_mut() {
        if let Some(child) = c.as_child_mut() {
            attach_schemas_recursively(child, filename, schemas);
        }
    }
    if schemas.is_some() {
        let taken = core::mem::replace(
            func,
            UnlinkedFunction::new(
                Vec::new(),
                Vec::new(),
                FunctionMetadata::default(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
        );
        *func = taken.with_ts_schemas(schemas.clone());
    }
}

fn strip_non_obligation_synth_names(
    func: &mut UnlinkedFunction,
    declared_ownership: &[(String, DeclaredOwnership)],
) {
    for c in func.constants_mut() {
        if let Some(child) = c.as_child_mut() {
            strip_non_obligation_synth_names(child, declared_ownership);
        }
    }
    let should_strip = func.func_name().is_some_and(|js_name| {
        let s = js_name.to_utf8_lossy();
        (s.starts_with('$') || s.starts_with("__pui_"))
            && !declared_ownership.iter().any(|(n, _)| n == &s)
    });
    if should_strip {
        let taken = core::mem::replace(
            func,
            UnlinkedFunction::new(
                Vec::new(),
                Vec::new(),
                FunctionMetadata::default(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ),
        );
        *func = taken.with_name(None);
    }
}

/// Wrap a finalized strict IIFE `bundle_fn` inside an outer script `UnlinkedFunction`
/// (`(() => { ... })()`), lower directly through `lower_owned_script_into_with_reports`,
/// and serialize to `.oxc` bytecode bytes!
/// Compiled `.oxc` bundle bytes, Perceus warnings, and structured reports.
pub type CompiledBundleOxc = (Vec<u8>, Vec<String>, Vec<PerceusFunctionReport>);

#[allow(clippy::too_many_arguments)]
pub fn compile_bundle_fn_to_oxc(
    mut bundle_fn: UnlinkedFunction,
    global_names: &[String],
    filename: &str,
    ts_schemas: Option<Rc<[TsStructSchema]>>,
    perceus_enabled: bool,
    perceus_warn: bool,
    perceus_report: bool,
    declared_ownership: &[(String, DeclaredOwnership)],
) -> Result<CompiledBundleOxc, String> {
    let js_filename = JsString::try_from_utf8(filename).map_err(|e| e.to_string())?;
    attach_schemas_recursively(&mut bundle_fn, &js_filename, &ts_schemas);
    strip_non_obligation_synth_names(&mut bundle_fn, declared_ownership);

    let mut outer = StackFnBuilder::new(None);
    for g in global_names {
        outer.capture_root_global(g)?;
    }
    let ret_local = outer.alloc_local(Some("<ret>"), false, false, TsTypeHint::Unknown)?;
    let child_idx = outer.add_child(bundle_fn)?;
    outer.emit(Instruction::Undefined);
    outer.emit(Instruction::PutLocal(ret_local));
    outer.emit(Instruction::FClosure(child_idx));
    outer.emit(Instruction::Call(0));
    outer.emit(Instruction::PutLocal(ret_local));
    outer.emit(Instruction::GetLocal(ret_local));
    outer.emit(Instruction::Return);
    let outer_fn = outer.finish(filename, ts_schemas)?;

    let mut runtime = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default())
        .map_err(|e| e.to_string())?;
    let lowered = lower_owned_script_into_with_reports(
        &mut runtime.compiler(),
        outer_fn,
        perceus_enabled,
        perceus_warn,
        perceus_report,
        true,
        declared_ownership,
    )
    .map_err(|e| e.to_string())?;
    let bytes = oxide_core::bytecode::image::encode_script(&runtime, lowered.function)
        .map_err(|e| e.to_string())?;
    Ok((bytes, lowered.diagnostics, lowered.reports))
}

// ============================================================================
// Multi-Module `FunctionTree` -> `bundle_fn` Direct IR Linker
// ============================================================================

/// Prepared module ready for linking into `bundle_fn`.
pub struct PreparedLinkModule {
    pub logical_path: String,
    pub lowered_root: UnlinkedFunction,
    /// Map from `lowered_root`'s `closure_index` -> either a `bundle_fn` local slot `(local, is_lexical)`
    /// or a global variable name `String`.
    pub closure_targets: Vec<ModuleClosureTarget>,
}

#[derive(Clone, Debug)]
pub enum ModuleClosureTarget {
    BundleLocal { local: u16, is_lexical: bool },
    Global(String),
}

/// Multi-module linker assembling lowered `FunctionTree` modules and compiler-synthesized
/// `UnlinkedFunction`s into a single strict lexical IIFE `UnlinkedFunction`.
pub struct ModuleIrLinker {
    pub bundle: StackFnBuilder,
    global_to_bundle_cv: BTreeMap<String, u16>,
    global_names: Vec<String>,
}

impl ModuleIrLinker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            bundle: StackFnBuilder::new(Some("__pui_bundle")),
            global_to_bundle_cv: BTreeMap::new(),
            global_names: Vec::new(),
        }
    }

    /// Ensure a global variable relay slot exists on `bundle` (pointing to the matching
    /// `ClosureSource::Global` slot on the outer script root).
    pub fn ensure_global(&mut self, name: &str) -> Result<u16, String> {
        if let Some(&cv) = self.global_to_bundle_cv.get(name) {
            return Ok(cv);
        }
        let outer_idx =
            u16::try_from(self.global_names.len()).map_err(|_| "too many globals".to_owned())?;
        self.global_names.push(name.to_owned());
        let bundle_cv = self.bundle.capture_parent_global(outer_idx, name)?;
        self.global_to_bundle_cv.insert(name.to_owned(), bundle_cv);
        Ok(bundle_cv)
    }

    #[must_use]
    pub fn global_names(&self) -> &[String] {
        &self.global_names
    }

    /// Link an ordered list of lowered modules (Phase A hoisted declarations across all modules,
    /// followed by Phase B authored module bodies in topological order).
    pub fn link_modules(&mut self, modules: Vec<PreparedLinkModule>) -> Result<(), String> {
        struct ExtractedMod {
            code: Vec<Instruction>,
            body_pc: usize,
            const_base: u32,
            local_base: u16,
            resolved_closures: Vec<ClosureMapping>,
        }

        let mut extracted = Vec::with_capacity(modules.len());
        for m in modules {
            let (code, constants, _meta, _args, local_defs, _closures) =
                m.lowered_root.into_parts();

            // Allocate module root scratch locals inside `bundle`
            let local_base = u16::try_from(self.bundle.locals.len())
                .map_err(|_| "bundle local overflow".to_owned())?;
            for def in local_defs {
                self.bundle.locals.push(def);
            }

            // Resolve every module-root closure slot to `ClosureMapping`
            let mut resolved_closures = Vec::with_capacity(m.closure_targets.len());
            for target in &m.closure_targets {
                match target {
                    ModuleClosureTarget::BundleLocal { local, is_lexical } => {
                        resolved_closures.push(ClosureMapping::BundleLocal {
                            local: *local,
                            is_lexical: *is_lexical,
                        });
                    }
                    ModuleClosureTarget::Global(gname) => {
                        let gcv = self.ensure_global(gname)?;
                        resolved_closures.push(ClosureMapping::BundleGlobal(gcv));
                    }
                }
            }

            // Remap direct child functions' `ClosureVariable`s so `ParentClosure(c)` -> `ParentLocal(L)`
            // / `ParentGlobal(c)` -> `ParentGlobal(bundle_gcv)` / `ParentLocal(l)` -> `ParentLocal(local_base + l)`!
            let const_base = u32::try_from(self.bundle.constants.len())
                .map_err(|_| "bundle constant overflow".to_owned())?;
            for mut c in constants {
                if let Some(child) = c.as_child_mut() {
                    for cv in child.closure_variables_mut() {
                        match cv.source {
                            ClosureSource::ParentLocal(l) => {
                                cv.source = ClosureSource::ParentLocal(
                                    local_base
                                        .checked_add(l)
                                        .ok_or_else(|| "child ParentLocal overflow".to_owned())?,
                                );
                            }
                            ClosureSource::ParentClosure(c_idx) => {
                                let mapped = resolved_closures
                                    .get(usize::from(c_idx))
                                    .copied()
                                    .ok_or_else(|| {
                                        format!(
                                            "out-of-bounds ParentClosure({c_idx}) in {}",
                                            m.logical_path
                                        )
                                    })?;
                                match mapped {
                                    ClosureMapping::BundleLocal { local, is_lexical } => {
                                        cv.source = ClosureSource::ParentLocal(local);
                                        cv.is_lexical = is_lexical;
                                        if cv.kind == ClosureVariableKind::ModuleImportView {
                                            cv.kind = ClosureVariableKind::Normal;
                                        }
                                    }
                                    ClosureMapping::BundleGlobal(gcv) => {
                                        cv.source = ClosureSource::ParentGlobal(gcv);
                                        cv.is_lexical = false;
                                        cv.is_const = false;
                                        cv.kind = ClosureVariableKind::Normal;
                                    }
                                }
                            }
                            ClosureSource::ParentGlobal(c_idx) => {
                                let mapped = resolved_closures
                                    .get(usize::from(c_idx))
                                    .copied()
                                    .ok_or_else(|| {
                                        format!(
                                            "out-of-bounds ParentGlobal({c_idx}) in {}",
                                            m.logical_path
                                        )
                                    })?;
                                match mapped {
                                    ClosureMapping::BundleGlobal(gcv) => {
                                        cv.source = ClosureSource::ParentGlobal(gcv);
                                    }
                                    ClosureMapping::BundleLocal { local, is_lexical } => {
                                        cv.source = ClosureSource::ParentLocal(local);
                                        cv.is_lexical = is_lexical;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                self.bundle.add_raw_constant(c)?;
            }

            // Locate the module hoist/body boundary installed by `install_module_declaration_hoists`:
            // `[0]: PushThis; [1]: IfFalse(body_pc); [2..body_pc-2]: hoists; [body_pc-2..body_pc]: Undefined, Return; [body_pc..len-2]: body`
            let body_pc = match (code.first(), code.get(1)) {
                (Some(Instruction::PushThis), Some(Instruction::IfFalse(target))) => {
                    *target as usize
                }
                _ => 0,
            };

            extracted.push(ExtractedMod {
                code,
                body_pc,
                const_base,
                local_base,
                resolved_closures,
            });
        }

        // Phase A: Emit all modules' hoisted `var` and `function` declarations first
        for em in &extracted {
            if em.body_pc >= 4 {
                let hoist_slice = &em.code[2..em.body_pc - 2];
                let closures = &em.resolved_closures;
                self.bundle.append_relocated_code(
                    hoist_slice,
                    2,
                    em.const_base,
                    em.local_base,
                    &|cv| {
                        closures
                            .get(usize::from(cv))
                            .copied()
                            .ok_or_else(|| format!("out-of-bounds closure {cv} in module hoist"))
                    },
                )?;
            }
        }

        // Phase B: Emit all modules' authored top-level bodies in topological order
        for em in &extracted {
            let end_pc = if em.code.len() >= em.body_pc + 2
                && matches!(
                    (&em.code[em.code.len() - 2], &em.code[em.code.len() - 1]),
                    (Instruction::Undefined, Instruction::Return)
                ) {
                em.code.len() - 2
            } else {
                em.code.len()
            };
            if end_pc > em.body_pc {
                let body_slice = &em.code[em.body_pc..end_pc];
                let closures = &em.resolved_closures;
                self.bundle.append_relocated_code(
                    body_slice,
                    em.body_pc,
                    em.const_base,
                    em.local_base,
                    &|cv| {
                        closures
                            .get(usize::from(cv))
                            .copied()
                            .ok_or_else(|| format!("out-of-bounds closure {cv} in module body"))
                    },
                )?;
            }
        }

        Ok(())
    }
}

// ============================================================================
// Direct JSX -> `FunctionIr::ops` Lowering (Zero TS-Text Round-Trip)
// ============================================================================

/// Ensure `fn_id` inside `tree` has a `ClosureVariable` capturing `root_closure_idx` on `tree.functions[0]`,
/// installing intermediate `ParentClosure` relays along the `parent` chain as needed.
pub(in crate::engine::compiler) fn ensure_closure_relay_from_module_root(
    tree: &mut FunctionTree<'_>,
    fn_id: FunctionId,
    root_closure_idx: u16,
    binding_name: &str,
) -> Result<u16, Error> {
    if fn_id == 0 {
        return Ok(root_closure_idx);
    }
    let mut chain = Vec::new();
    let mut cur = fn_id;
    while cur != 0 {
        chain.push(cur);
        cur = tree.functions[cur]
            .parent
            .ok_or_else(|| Error::internal("JSX owner function missing parent link"))?
            .function;
    }
    chain.reverse();

    let mut parent_cv = root_closure_idx;
    let js_name = JsString::try_from_utf8(binding_name)?;
    for &fid in &chain {
        if let Some(existing) = tree.functions[fid]
            .closure_variables
            .iter()
            .position(|cv| cv.source == ClosureSource::ParentClosure(parent_cv))
        {
            parent_cv = existing as u16;
            continue;
        }
        let name_const = ensure_ir_string_const(&mut tree.functions[fid], js_name.clone())?;
        let next_cv = u16::try_from(tree.functions[fid].closure_variables.len())
            .map_err(|_| Error::internal("too many closure variables"))?;
        tree.functions[fid].closure_variables.push(ClosureVariable {
            source: ClosureSource::ParentClosure(parent_cv),
            name: ClosureVariableName::Constant(name_const),
            is_lexical: true,
            is_const: true,
            kind: ClosureVariableKind::Normal,
        });
        tree.functions[fid].closure_index = None;
        parent_cv = next_cv;
    }
    Ok(parent_cv)
}

pub(in crate::engine::compiler) fn ensure_ir_string_const(
    func: &mut FunctionIr,
    value: JsString,
) -> Result<u32, Error> {
    if let Some(&idx) = func.string_constants.get(&value) {
        return Ok(idx);
    }
    let idx = u32::try_from(func.constants.len())
        .map_err(|_| Error::internal("IR constant pool overflow"))?;
    func.string_constants.insert(value.clone(), idx);
    func.constants
        .push(IrConstant::Primitive(PrimitiveValue::String(value)));
    Ok(idx)
}

/// Expand every `IrOp::UiJsx(node_id)` in `tree` into direct `jsx(type, props, key?)` IR operations
/// referencing `root_jsx_closure_idx` on `tree.functions[0]` (`packages/perceus-ui/src/jsx-runtime.ts`).
pub(in crate::engine::compiler) fn expand_jsx_to_runtime_calls_in_tree(
    tree: &mut FunctionTree<'_>,
    root_jsx_closure_idx: u16,
) -> Result<(), Error> {
    if tree.jsx_views.is_empty() {
        return Ok(());
    }
    let jsx_nodes = tree.jsx_views.clone();
    // Process in increasing `node.id` (post-order), so any nested `IrOp::UiJsx` inside a `{cond ? <A/> : <B/>}`
    // expression slice is expanded BEFORE its enclosing `IrOp::UiJsx`!
    for node_id in 0..jsx_nodes.len() {
        let owner_fn = jsx_nodes[node_id].owner_function;
        let Some(ui_jsx_op_idx) = tree.functions[owner_fn]
            .ops
            .iter()
            .position(|sop| matches!(sop.op, IrOp::UiJsx(id) if id as usize == node_id))
        else {
            // Direct `FrontEndJsxChild::Element` or `FrontEndJsxAttrValue::Jsx` without standalone `UiJsx`:
            // expanded inline when its outermost `UiJsx` ancestor is processed.
            continue;
        };

        let jsx_cv = ensure_closure_relay_from_module_root(
            tree,
            owner_fn,
            root_jsx_closure_idx,
            "__pui_jsx",
        )?;

        let first_op_idx = find_min_mark_start_in_jsx_subtree(tree, owner_fn, node_id, &jsx_nodes)
            .unwrap_or(ui_jsx_op_idx)
            .min(ui_jsx_op_idx);

        let mut replacement = Vec::new();
        build_jsx_node_ir_ops(
            tree,
            owner_fn,
            node_id,
            &jsx_nodes,
            jsx_cv,
            &mut replacement,
        )?;

        ForwardIrBuilder::replace_range_once(
            &mut tree.functions[owner_fn],
            first_op_idx..(ui_jsx_op_idx + 1),
            replacement,
            false,
        )?;
    }
    Ok(())
}

fn find_min_mark_start_in_jsx_subtree(
    tree: &FunctionTree<'_>,
    owner_fn: FunctionId,
    node_id: usize,
    all_nodes: &[FrontEndJsxNode],
) -> Option<usize> {
    let mut expr_ids = Vec::new();
    collect_direct_jsx_expr_ids(node_id, all_nodes, &mut expr_ids);
    if expr_ids.is_empty() {
        return None;
    }
    let ops = &tree.functions[owner_fn].ops;
    let mut min_idx = None;
    for (idx, sop) in ops.iter().enumerate() {
        if let IrOp::UiMark(mid) = sop.op
            && let Some(UiMarkKind::JsxExprStart(eid)) = tree.ui_meta.marks.get(mid as usize)
            && expr_ids.contains(eid)
        {
            min_idx = Some(min_idx.map_or(idx, |m: usize| m.min(idx)));
        }
    }
    min_idx
}

fn collect_direct_jsx_expr_ids(node_id: usize, all_nodes: &[FrontEndJsxNode], out: &mut Vec<u32>) {
    let node = &all_nodes[node_id];
    if let Some(eid) = node.tag_mark_expr_id {
        out.push(eid);
    }
    for attr in &node.attributes {
        match attr {
            FrontEndJsxAttr::Named { value, .. } => match value {
                FrontEndJsxAttrValue::Expr {
                    mark_expr_id: Some(eid),
                    ..
                } => out.push(*eid),
                FrontEndJsxAttrValue::Jsx(cid) => {
                    collect_direct_jsx_expr_ids(*cid, all_nodes, out);
                }
                _ => {}
            },
            FrontEndJsxAttr::Spread {
                mark_expr_id: Some(eid),
                ..
            } => out.push(*eid),
            FrontEndJsxAttr::Spread { .. } => {}
        }
    }
    for child in &node.children {
        match child {
            FrontEndJsxChild::Element(cid) => collect_direct_jsx_expr_ids(*cid, all_nodes, out),
            FrontEndJsxChild::Expr {
                mark_expr_id: Some(eid),
                ..
            } => out.push(*eid),
            _ => {}
        }
    }
}

fn append_cloned_expr_slice(
    src_ops: &[SpannedIrOp],
    range: Range<usize>,
    dst: &mut Vec<SpannedIrOp>,
) -> Result<(), Error> {
    let dst_start = dst.len();
    for i in range.clone() {
        let mut op_copy = clone_spanned_ir_op(&src_ops[i]);
        if let IrOp::Bytecode(ref mut insn) = op_copy.op
            && let Some(target) = instruction_jump_target_mut(insn)
        {
            let old_t = *target as usize;
            if old_t >= range.start && old_t <= range.end {
                let relocated = dst_start + (old_t - range.start);
                *target =
                    u32::try_from(relocated).map_err(|_| Error::internal("JSX jump overflow"))?;
            }
        }
        dst.push(op_copy);
    }
    Ok(())
}

fn build_jsx_node_ir_ops(
    tree: &mut FunctionTree<'_>,
    owner_fn: FunctionId,
    node_id: usize,
    all_nodes: &[FrontEndJsxNode],
    jsx_cv: u16,
    out: &mut Vec<SpannedIrOp>,
) -> Result<(), Error> {
    let node = &all_nodes[node_id];

    // 1. Callee `jsx`
    out.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::GetVarRef(jsx_cv)),
        pc_site: None,
    });

    // 2. Arg 0: element type (`"__pui_fragment"`, resolved tag expression, or intrinsic string)
    match (&node.tag, node.tag_mark_expr_id) {
        (None, _) => {
            let c = ensure_ir_string_const(
                &mut tree.functions[owner_fn],
                JsString::from_static("__pui_fragment"),
            )?;
            out.push(SpannedIrOp {
                op: IrOp::PushConstant(c),
                pc_site: None,
            });
        }
        (Some(_), Some(tag_eid)) => {
            let range = tree
                .ui_meta
                .locate_jsx_expr_ops(&tree.functions[owner_fn].ops, tag_eid)
                .ok_or_else(|| Error::internal("missing JSX tag expression slice"))?;
            append_cloned_expr_slice(&tree.functions[owner_fn].ops, range, out)?;
        }
        (Some(tag_str), None) => {
            let c = ensure_ir_string_const(
                &mut tree.functions[owner_fn],
                JsString::try_from_utf8(tag_str)?,
            )?;
            out.push(SpannedIrOp {
                op: IrOp::PushConstant(c),
                pc_site: None,
            });
        }
    }

    // 3. Arg 1: props object `{ ...attrs, children? }`
    out.push(SpannedIrOp {
        op: IrOp::Bytecode(Instruction::Object),
        pc_site: None,
    });
    let mut key_attr: Option<FrontEndJsxAttrValue> = None;
    for attr in &node.attributes {
        match attr {
            FrontEndJsxAttr::Named { name, value, .. } => {
                if name == "key" {
                    key_attr = Some(value.clone());
                    continue;
                }
                emit_jsx_attr_value_ops(tree, owner_fn, value, all_nodes, jsx_cv, out)?;
                let key_c = ensure_ir_string_const(
                    &mut tree.functions[owner_fn],
                    JsString::try_from_utf8(name)?,
                )?;
                out.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::DefineField(key_c)),
                    pc_site: None,
                });
            }
            FrontEndJsxAttr::Spread { mark_expr_id, .. } => {
                let eid = mark_expr_id
                    .ok_or_else(|| Error::internal("JSX spread attribute missing mark id"))?;
                let range = tree
                    .ui_meta
                    .locate_jsx_expr_ops(&tree.functions[owner_fn].ops, eid)
                    .ok_or_else(|| Error::internal("missing JSX spread expression slice"))?;
                append_cloned_expr_slice(&tree.functions[owner_fn].ops, range, out)?;
                out.push(SpannedIrOp {
                    op: IrOp::Bytecode(Instruction::CopyDataProperties),
                    pc_site: None,
                });
            }
        }
    }

    if !node.children.is_empty() {
        let has_spread_child = node.children.iter().any(|c| {
            matches!(
                c,
                FrontEndJsxChild::Expr {
                    is_spread: true,
                    ..
                }
            )
        });
        if node.children.len() == 1 && !has_spread_child {
            emit_jsx_child_ops(tree, owner_fn, &node.children[0], all_nodes, jsx_cv, out)?;
        } else if !has_spread_child {
            for ch in &node.children {
                emit_jsx_child_ops(tree, owner_fn, ch, all_nodes, jsx_cv, out)?;
            }
            let cnt = u16::try_from(node.children.len())
                .map_err(|_| Error::internal("too many JSX children"))?;
            out.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::ArrayFrom(cnt)),
                pc_site: None,
            });
        } else {
            out.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::ArrayFrom(0)),
                pc_site: None,
            });
            out.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::PushI32(0)),
                pc_site: None,
            });
            for ch in &node.children {
                match ch {
                    FrontEndJsxChild::Expr {
                        is_spread: true,
                        mark_expr_id: Some(eid),
                        ..
                    } => {
                        let range = tree
                            .ui_meta
                            .locate_jsx_expr_ops(&tree.functions[owner_fn].ops, *eid)
                            .ok_or_else(|| Error::internal("missing JSX spread child slice"))?;
                        append_cloned_expr_slice(&tree.functions[owner_fn].ops, range, out)?;
                        out.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Append),
                            pc_site: None,
                        });
                    }
                    other => {
                        emit_jsx_child_ops(tree, owner_fn, other, all_nodes, jsx_cv, out)?;
                        out.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::DefineArrayEl),
                            pc_site: None,
                        });
                        out.push(SpannedIrOp {
                            op: IrOp::Bytecode(Instruction::Inc),
                            pc_site: None,
                        });
                    }
                }
            }
            out.push(SpannedIrOp {
                op: IrOp::Bytecode(Instruction::Drop),
                pc_site: None,
            });
        }
        let children_c = ensure_ir_string_const(
            &mut tree.functions[owner_fn],
            JsString::from_static("children"),
        )?;
        out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::DefineField(children_c)),
            pc_site: None,
        });
    }

    // 4. Optional Arg 2: `key`, then `Call(2)` or `Call(3)`
    if let Some(kv) = &key_attr {
        emit_jsx_attr_value_ops(tree, owner_fn, kv, all_nodes, jsx_cv, out)?;
        out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(3)),
            pc_site: None,
        });
    } else {
        out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::Call(2)),
            pc_site: None,
        });
    }

    Ok(())
}

fn emit_jsx_attr_value_ops(
    tree: &mut FunctionTree<'_>,
    owner_fn: FunctionId,
    val: &FrontEndJsxAttrValue,
    all_nodes: &[FrontEndJsxNode],
    jsx_cv: u16,
    out: &mut Vec<SpannedIrOp>,
) -> Result<(), Error> {
    match val {
        FrontEndJsxAttrValue::BoolShorthand => out.push(SpannedIrOp {
            op: IrOp::Bytecode(Instruction::PushTrue),
            pc_site: None,
        }),
        FrontEndJsxAttrValue::String { value, .. } => {
            let c = ensure_ir_string_const(
                &mut tree.functions[owner_fn],
                JsString::try_from_utf8(value)?,
            )?;
            out.push(SpannedIrOp {
                op: IrOp::PushConstant(c),
                pc_site: None,
            });
        }
        FrontEndJsxAttrValue::Expr { mark_expr_id, .. } => {
            let eid = mark_expr_id
                .ok_or_else(|| Error::internal("JSX attribute expression missing mark id"))?;
            let range = tree
                .ui_meta
                .locate_jsx_expr_ops(&tree.functions[owner_fn].ops, eid)
                .ok_or_else(|| Error::internal("missing JSX attribute expression slice"))?;
            append_cloned_expr_slice(&tree.functions[owner_fn].ops, range, out)?;
        }
        FrontEndJsxAttrValue::Jsx(child_id) => {
            build_jsx_node_ir_ops(tree, owner_fn, *child_id, all_nodes, jsx_cv, out)?;
        }
    }
    Ok(())
}

fn emit_jsx_child_ops(
    tree: &mut FunctionTree<'_>,
    owner_fn: FunctionId,
    child: &FrontEndJsxChild,
    all_nodes: &[FrontEndJsxNode],
    jsx_cv: u16,
    out: &mut Vec<SpannedIrOp>,
) -> Result<(), Error> {
    match child {
        FrontEndJsxChild::Text { value, .. } => {
            let c = ensure_ir_string_const(
                &mut tree.functions[owner_fn],
                JsString::try_from_utf8(value)?,
            )?;
            out.push(SpannedIrOp {
                op: IrOp::PushConstant(c),
                pc_site: None,
            });
        }
        FrontEndJsxChild::Element(cid) => {
            build_jsx_node_ir_ops(tree, owner_fn, *cid, all_nodes, jsx_cv, out)?;
        }
        FrontEndJsxChild::Expr { mark_expr_id, .. } => {
            let eid = mark_expr_id
                .ok_or_else(|| Error::internal("JSX child expression missing mark id"))?;
            let range = tree
                .ui_meta
                .locate_jsx_expr_ops(&tree.functions[owner_fn].ops, eid)
                .ok_or_else(|| Error::internal("missing JSX child expression slice"))?;
            append_cloned_expr_slice(&tree.functions[owner_fn].ops, range, out)?;
        }
    }
    Ok(())
}

/// Single-pass forward IR stream builder (`Implementation §2.12`).
///
/// Copies unchanged ops and emits planned replacement sequences into a fresh
/// `Vec<SpannedIrOp>` without splicing into an existing `FunctionIr::ops` buffer,
/// then relocates all external jump targets and `scoped_functions` indices once on `finish`.
pub(in crate::engine::compiler) struct ForwardIrBuilder {
    orig_len: usize,
    out: Vec<SpannedIrOp>,
    old_to_new: Vec<Option<usize>>,
    copied_jump_sites: Vec<usize>,
    modified: bool,
}

impl ForwardIrBuilder {
    pub(in crate::engine::compiler) fn new(orig_len: usize) -> Self {
        Self {
            orig_len,
            out: Vec::with_capacity(orig_len),
            old_to_new: vec![None; orig_len + 1],
            copied_jump_sites: Vec::new(),
            modified: false,
        }
    }

    pub(in crate::engine::compiler) fn copy_op(&mut self, old_pc: usize, op: SpannedIrOp) {
        let out_idx = self.out.len();
        if self.old_to_new[old_pc].is_none() {
            self.old_to_new[old_pc] = Some(out_idx);
        }
        if let IrOp::Bytecode(ref insn) = op.op
            && matches!(
                insn,
                Instruction::Goto(_)
                    | Instruction::IfFalse(_)
                    | Instruction::IfTrue(_)
                    | Instruction::Catch(_)
                    | Instruction::Gosub(_)
            )
        {
            self.copied_jump_sites.push(out_idx);
        }
        self.out.push(op);
    }

    /// Emit `ops` (whose internal jump targets are 0-based within `ops`) immediately before `old_pc`.
    /// When `anchor_jumps_to_inserted` is true, external jumps targeting `old_pc` land at the start
    /// of the inserted sequence; otherwise they land on the op emitted for `old_pc` afterwards.
    pub(in crate::engine::compiler) fn emit_insert_before(
        &mut self,
        old_pc: usize,
        mut ops: Vec<SpannedIrOp>,
        anchor_jumps_to_inserted: bool,
    ) -> Result<(), Error> {
        let base = self.out.len();
        if anchor_jumps_to_inserted && self.old_to_new[old_pc].is_none() {
            self.old_to_new[old_pc] = Some(base);
        }
        Self::shift_internal_jumps(&mut ops, base)?;
        self.out.extend(ops);
        self.modified = true;
        Ok(())
    }

    /// Emit `replacement` (whose internal jump targets are 0-based within `replacement`) in place of `old_range`.
    pub(in crate::engine::compiler) fn emit_replacement(
        &mut self,
        old_range: Range<usize>,
        mut replacement: Vec<SpannedIrOp>,
    ) -> Result<(), Error> {
        let base = self.out.len();
        if old_range.start < old_range.end && self.old_to_new[old_range.start].is_none() {
            self.old_to_new[old_range.start] = Some(base);
        }
        Self::shift_internal_jumps(&mut replacement, base)?;
        self.out.extend(replacement);
        if old_range.start + 1 < old_range.end {
            for slot in &mut self.old_to_new[(old_range.start + 1)..old_range.end] {
                if slot.is_none() {
                    *slot = Some(base);
                }
            }
        }
        self.modified = true;
        Ok(())
    }

    /// Single-shot forward stream build that replaces `old_range` with `replacement` in `func.ops`.
    pub(in crate::engine::compiler) fn replace_range_once(
        func: &mut FunctionIr,
        old_range: Range<usize>,
        replacement: Vec<SpannedIrOp>,
        anchor_empty_insert_to_inserted: bool,
    ) -> Result<(), Error> {
        let orig_ops = std::mem::take(&mut func.ops);
        let mut fb = Self::new(orig_ops.len());
        let mut repl = Some(replacement);
        let mut idx = 0usize;
        for op in orig_ops {
            if idx == old_range.start {
                if let Some(r) = repl.take() {
                    if old_range.is_empty() {
                        fb.emit_insert_before(idx, r, anchor_empty_insert_to_inserted)?;
                        fb.copy_op(idx, op);
                    } else {
                        fb.emit_replacement(old_range.clone(), r)?;
                    }
                }
            } else if idx < old_range.start || idx >= old_range.end {
                fb.copy_op(idx, op);
            }
            idx += 1;
        }
        if old_range.is_empty()
            && old_range.start == idx
            && let Some(r) = repl.take()
        {
            fb.emit_insert_before(idx, r, anchor_empty_insert_to_inserted)?;
        }
        fb.finish(func)?;
        Ok(())
    }

    fn shift_internal_jumps(ops: &mut [SpannedIrOp], base: usize) -> Result<(), Error> {
        for sop in ops {
            if let IrOp::Bytecode(ref mut insn) = sop.op
                && let Some(target) = instruction_jump_target_mut(insn)
                && *target != u32::MAX
            {
                let abs = base
                    .checked_add(*target as usize)
                    .ok_or_else(|| Error::internal("ForwardIrBuilder internal jump overflow"))?;
                *target = u32::try_from(abs)
                    .map_err(|_| Error::internal("ForwardIrBuilder internal jump u32 overflow"))?;
            }
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn finish(
        mut self,
        func: &mut FunctionIr,
    ) -> Result<bool, Error> {
        if self.old_to_new[self.orig_len].is_none() {
            self.old_to_new[self.orig_len] = Some(self.out.len());
        }
        let mut next_known = self.out.len();
        for slot in self.old_to_new.iter_mut().rev() {
            if let Some(v) = *slot {
                next_known = v;
            } else {
                *slot = Some(next_known);
            }
        }

        for out_idx in self.copied_jump_sites {
            if let IrOp::Bytecode(ref mut insn) = self.out[out_idx].op
                && let Some(target) = instruction_jump_target_mut(insn)
                && *target != u32::MAX
            {
                let old_t = *target as usize;
                let new_t =
                    self.old_to_new.get(old_t).and_then(|v| *v).ok_or_else(|| {
                        Error::internal("ForwardIrBuilder jump target out of range")
                    })?;
                *target = u32::try_from(new_t)
                    .map_err(|_| Error::internal("ForwardIrBuilder jump target u32 overflow"))?;
            }
        }

        for scoped in &mut func.scoped_functions {
            if let Some(Some(new_pc)) = self.old_to_new.get(scoped.authored_closure) {
                scoped.authored_closure = *new_pc;
            }
        }

        func.ops = self.out;
        Ok(self.modified)
    }
}

pub(crate) fn instruction_jump_target_mut(insn: &mut Instruction) -> Option<&mut u32> {
    match insn {
        Instruction::Goto(t)
        | Instruction::IfFalse(t)
        | Instruction::IfTrue(t)
        | Instruction::Catch(t)
        | Instruction::Gosub(t) => Some(t),
        _ => None,
    }
}

pub(in crate::engine::compiler) fn clone_spanned_ir_op(sop: &SpannedIrOp) -> SpannedIrOp {
    let op = match &sop.op {
        IrOp::Bytecode(i) => IrOp::Bytecode(i.clone()),
        IrOp::ImportMeta { span, scope } => IrOp::ImportMeta {
            span: *span,
            scope: *scope,
        },
        IrOp::EnterScope(s) => IrOp::EnterScope(*s),
        IrOp::PrepareCatchScope(s) => IrOp::PrepareCatchScope(*s),
        IrOp::LeaveScope(s) => IrOp::LeaveScope(*s),
        IrOp::ParameterInitializationEnd => IrOp::ParameterInitializationEnd,
        IrOp::TemplateCall {
            argument_count,
            method,
        } => IrOp::TemplateCall {
            argument_count: *argument_count,
            method: *method,
        },
        IrOp::EvalCall {
            arguments,
            scope,
            environment,
        } => IrOp::EvalCall {
            arguments: *arguments,
            scope: *scope,
            environment: *environment,
        },
        IrOp::PushConstant(c) => IrOp::PushConstant(*c),
        IrOp::MakeClosure(c) => IrOp::MakeClosure(*c),
        IrOp::GlobalSet(c) => IrOp::GlobalSet(*c),
        IrOp::CapturedLexicalSet(c) => IrOp::CapturedLexicalSet(*c),
        IrOp::DynamicIdentifier { access, operand } => IrOp::DynamicIdentifier {
            access: *access,
            operand: *operand,
        },
        IrOp::DynamicIdentifierReference { access, operand } => IrOp::DynamicIdentifierReference {
            access: *access,
            operand: *operand,
        },
        IrOp::Identifier {
            name,
            span,
            scope,
            access,
        } => IrOp::Identifier {
            name: *name,
            span: *span,
            scope: *scope,
            access: *access,
        },
        IrOp::IdentifierReference {
            name,
            span,
            scope,
            access,
        } => IrOp::IdentifierReference {
            name: *name,
            span: *span,
            scope: *scope,
            access: *access,
        },
        IrOp::PrivateField {
            name,
            span,
            scope,
            access,
        } => IrOp::PrivateField {
            name: *name,
            span: *span,
            scope: *scope,
            access: *access,
        },
        IrOp::UiJsx(id) => IrOp::UiJsx(*id),
        IrOp::UiMark(id) => IrOp::UiMark(*id),
    };
    SpannedIrOp {
        op,
        pc_site: sop.pc_site,
    }
}

/// Lower a module `FunctionTree` directly into an [`UnlinkedFunction`] ready for [`ModuleIrLinker`].
pub(in crate::engine::compiler) fn lower_ui_module_tree(
    tree: FunctionTree<'_>,
) -> Result<UnlinkedFunction, Error> {
    lower_unlinked_tree(tree, DebugInfoMode::StripSource)
}

pub(in crate::engine::compiler) fn lower_ui_module_tree_with_debug(
    tree: FunctionTree<'_>,
    strip_all_debug: bool,
) -> Result<UnlinkedFunction, Error> {
    lower_unlinked_tree(
        tree,
        if strip_all_debug {
            DebugInfoMode::StripDebug
        } else {
            DebugInfoMode::StripSource
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::code::function::metadata::TsFieldType;
    use crate::engine::compiler::ui::front_end::parse_and_resolve_ui_module;
    use crate::source::text::SourceText;

    #[test]
    fn stack_fn_builder_emits_perceus_qualified_spread_and_array_push() {
        // Schema 0: `{ count: number, rows: number[] }`
        let schemas: Rc<[TsStructSchema]> = Rc::from(vec![TsStructSchema {
            fields: vec![
                ("count".into(), TsFieldType::Number),
                ("rows".into(), TsFieldType::Array),
            ]
            .into_boxed_slice(),
        }]);

        let mut step_fn = StackFnBuilder::new(Some("__pui_tx_test"));
        step_fn.add_param("m", TsTypeHint::Struct(0)).unwrap();
        step_fn.add_param("val", TsTypeHint::Number).unwrap();
        step_fn.set_return_hint(TsTypeHint::Struct(0));

        // `return { ...m, count: m.count + 1, rows: [...m.rows, val] }`
        step_fn.emit(Instruction::Object);
        step_fn.emit(Instruction::GetArg(0));
        step_fn.emit(Instruction::CopyDataProperties);
        // `count: m.count + 1`
        step_fn.emit(Instruction::GetArg(0));
        step_fn.get_field("count").unwrap();
        step_fn.push_i32(1);
        step_fn.emit(Instruction::Add);
        step_fn.define_field("count").unwrap();
        // `rows: [...m.rows, val]`
        step_fn
            .emit_reuse_array_push(
                |b| {
                    b.emit(Instruction::GetArg(0));
                    b.get_field("rows")
                },
                |b| {
                    b.emit(Instruction::GetArg(1));
                    Ok(())
                },
            )
            .unwrap();
        step_fn.define_field("rows").unwrap();
        step_fn.emit(Instruction::Return);

        let step_unlinked = step_fn.finish("test.tsx", Some(schemas.clone())).unwrap();

        let mut linker = ModuleIrLinker::new();
        let fn_local = linker
            .bundle
            .alloc_local(Some("__pui_tx_test"), true, true, TsTypeHint::Unknown)
            .unwrap();
        let fn_const = linker.bundle.add_child(step_unlinked).unwrap();
        linker.bundle.emit(Instruction::FClosure(fn_const));
        linker.bundle.emit(Instruction::InitializeLocal(fn_local));
        linker.bundle.emit(Instruction::GetLocalCheck(fn_local));
        linker.bundle.emit(Instruction::Return);

        let gnames = linker.global_names().to_vec();
        let bundle_fn = linker
            .bundle
            .finish("test.tsx", Some(schemas.clone()))
            .unwrap();

        let contracts = vec![(
            "__pui_tx_test".to_owned(),
            DeclaredOwnership::TreeUniqueInOut,
        )];
        let (oxc, _diags, reports) = compile_bundle_fn_to_oxc(
            bundle_fn,
            &gnames,
            "test.tsx",
            Some(schemas),
            true,
            true,
            true,
            &contracts,
        )
        .expect("direct UnlinkedFunction -> OXBC compilation");

        assert!(crate::engine::api::image::is_script_image(&oxc));
        let rep = reports
            .iter()
            .find(|r| r.function_name == "__pui_tx_test")
            .expect("PerceusFunctionReport for __pui_tx_test");
        assert!(rep.granted_unique, "expected granted_unique: {rep:?}");
        assert!(
            rep.granted_tree_unique,
            "expected granted_tree_unique: {rep:?}"
        );
        assert_eq!(rep.subtree_object_escapes, 0, "expected 0 escapes: {rep:?}");
        assert!(rep.array_ops >= 1, "expected E4 array_ops >= 1: {rep:?}");
    }

    #[test]
    fn module_ir_linker_links_tsx_and_jsx_runtime_with_zero_text_roundtrip() {
        let jsx_src = SourceText::from_utf8(
            r#"
            export const Fragment = "__pui_fragment";
            export function jsx(type: any, props: any, key?: any): any {
                return { type, props, key: key ?? null };
            }
            "#,
        );
        let app_src = SourceText::from_utf8(
            r#"
            function Badge(props: { label: string }): any {
                return <View class="p-1">{props.label}</View>;
            }
            const View = "View";
            export function render(ok: boolean): any {
                return <>{ok ? <Badge key="b1" label="yes" /> : <View class="no" />}</>;
            }
            "#,
        );

        let jsx_tree = parse_and_resolve_ui_module(&jsx_src, "jsx-runtime.ts").unwrap();
        let mut app_tree = parse_and_resolve_ui_module(&app_src, "app.tsx").unwrap();

        // Add a synthetic import closure slot on `app_tree.functions[0]` pointing to `jsx`
        let jsx_name_c =
            ensure_ir_string_const(&mut app_tree.functions[0], JsString::from_static("jsx"))
                .unwrap();
        let app_jsx_cv = app_tree.functions[0].closure_variables.len() as u16;
        app_tree.functions[0]
            .closure_variables
            .push(ClosureVariable {
                source: ClosureSource::ModuleImport,
                name: ClosureVariableName::Constant(jsx_name_c),
                is_lexical: true,
                is_const: true,
                kind: ClosureVariableKind::Normal,
            });
        expand_jsx_to_runtime_calls_in_tree(&mut app_tree, app_jsx_cv).unwrap();

        let mut linker = ModuleIrLinker::new();
        // Allocate bundle locals for `Fragment`, `jsx`, `Badge`, `View`, `render`
        let loc_frag = linker
            .bundle
            .alloc_local(Some("Fragment"), true, true, TsTypeHint::Unknown)
            .unwrap();
        let loc_jsx = linker
            .bundle
            .alloc_local(Some("jsx"), false, false, TsTypeHint::Unknown)
            .unwrap();
        let loc_badge = linker
            .bundle
            .alloc_local(Some("Badge"), false, false, TsTypeHint::Unknown)
            .unwrap();
        let loc_view = linker
            .bundle
            .alloc_local(Some("View"), true, true, TsTypeHint::Unknown)
            .unwrap();
        let loc_render = linker
            .bundle
            .alloc_local(Some("render"), false, false, TsTypeHint::Unknown)
            .unwrap();

        let map_tree_closures =
            |tree: &FunctionTree<'_>, map_name: &dyn Fn(&str) -> Option<(u16, bool)>| {
                tree.functions[0]
                    .closure_variables
                    .iter()
                    .map(|cv| {
                        let ClosureVariableName::Constant(nc) = cv.name else {
                            panic!("expected named module closure");
                        };
                        let IrConstant::Primitive(PrimitiveValue::String(ref s)) =
                            tree.functions[0].constants[nc as usize]
                        else {
                            panic!("expected string constant");
                        };
                        let name = s.to_utf8_lossy();
                        if matches!(cv.source, ClosureSource::Global) {
                            ModuleClosureTarget::Global(name)
                        } else if let Some((local, is_lex)) = map_name(&name) {
                            ModuleClosureTarget::BundleLocal {
                                local,
                                is_lexical: is_lex,
                            }
                        } else {
                            panic!("unmapped module binding {name}");
                        }
                    })
                    .collect::<Vec<_>>()
            };

        let jsx_targets = map_tree_closures(&jsx_tree, &|n| match n {
            "Fragment" => Some((loc_frag, true)),
            "jsx" => Some((loc_jsx, false)),
            _ => None,
        });
        let app_targets = map_tree_closures(&app_tree, &|n| match n {
            "jsx" => Some((loc_jsx, false)),
            "Badge" => Some((loc_badge, false)),
            "View" => Some((loc_view, true)),
            "render" => Some((loc_render, false)),
            _ => None,
        });

        // Initialize TDZ on lexical bundle locals before running module bodies
        linker
            .bundle
            .emit(Instruction::SetLocalUninitialized(loc_frag));
        linker
            .bundle
            .emit(Instruction::SetLocalUninitialized(loc_view));

        linker
            .link_modules(vec![
                PreparedLinkModule {
                    logical_path: "jsx-runtime.ts".to_owned(),
                    lowered_root: lower_ui_module_tree(jsx_tree).unwrap(),
                    closure_targets: jsx_targets,
                },
                PreparedLinkModule {
                    logical_path: "app.tsx".to_owned(),
                    lowered_root: lower_ui_module_tree(app_tree).unwrap(),
                    closure_targets: app_targets,
                },
            ])
            .unwrap();

        // Call `render(true)` and store JSON string on `globalThis.__out`!
        let json_g = linker.ensure_global("JSON").unwrap();
        let gt_g = linker.ensure_global("globalThis").unwrap();
        linker.bundle.emit(Instruction::GetVar(gt_g));
        linker.bundle.emit(Instruction::GetVar(json_g));
        linker.bundle.get_field2("stringify").unwrap();
        linker.bundle.emit(Instruction::GetLocal(loc_render));
        linker.bundle.push_bool(true);
        linker.bundle.emit(Instruction::Call(1));
        linker.bundle.emit(Instruction::CallMethod(1));
        linker.bundle.put_field("__out").unwrap();
        linker.bundle.emit(Instruction::Undefined);
        linker.bundle.emit(Instruction::Return);

        let gnames = linker.global_names().to_vec();
        let bundle_fn = linker.bundle.finish("bundle.tsx", None).unwrap();
        let (oxc, _, _) = compile_bundle_fn_to_oxc(
            bundle_fn,
            &gnames,
            "bundle.tsx",
            None,
            true,
            false,
            false,
            &[],
        )
        .unwrap();

        let rt = crate::Runtime::new();
        let ctx = rt.context();
        ctx.eval_image_bytes(&oxc).unwrap();
        let out: String = ctx.eval_as("globalThis.__out").unwrap();
        assert!(out.contains("\"type\":\"__pui_fragment\""), "{out}");
        assert!(out.contains("\"key\":\"b1\""), "{out}");
        assert!(out.contains("\"label\":\"yes\""), "{out}");
    }
}
