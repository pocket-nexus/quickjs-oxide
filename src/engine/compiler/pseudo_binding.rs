//! Lazy pseudo-bindings (`this`, `new.target`, `home_object`, `this_active_func`)
//! resolved into Register HIR prologues.

use super::MAX_LOCAL_VARIABLES;
use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{
    BlockId, EvalKind, FunctionId, FunctionKind, HirInsn, HirOp, HirTree, VReg,
};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage, ResolvedBinding};
use crate::engine::compiler::resolution::lookup_interned_name;

pub(super) const THIS_LOCAL_NAME: &str = "<this>";
pub(super) const NEW_TARGET_LOCAL_NAME: &str = "<new.target>";
pub(super) const HOME_OBJECT_LOCAL_NAME: &str = "<home_object>";
pub(super) const ACTIVE_FUNCTION_LOCAL_NAME: &str = "<this_active_func>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PseudoBinding {
    HomeObject,
    ActiveFunction,
    This,
    NewTarget,
}

impl PseudoBinding {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::HomeObject => HOME_OBJECT_LOCAL_NAME,
            Self::ActiveFunction => ACTIVE_FUNCTION_LOCAL_NAME,
            Self::This => THIS_LOCAL_NAME,
            Self::NewTarget => NEW_TARGET_LOCAL_NAME,
        }
    }

    pub(super) fn from_name(name: &str) -> Option<Self> {
        match name {
            HOME_OBJECT_LOCAL_NAME => Some(Self::HomeObject),
            ACTIVE_FUNCTION_LOCAL_NAME => Some(Self::ActiveFunction),
            THIS_LOCAL_NAME => Some(Self::This),
            NEW_TARGET_LOCAL_NAME => Some(Self::NewTarget),
            _ => None,
        }
    }
}

/// Prepend hidden pseudo-local initializations to the entry block of each
/// function that lazily allocated them. Derived `this` stays in TDZ until
/// `super()` initializes it.
pub(super) fn install_pseudo_binding_prologues(tree: &mut HirTree) -> Result<(), Error> {
    for slot in &mut tree.functions {
        let Some(function) = slot.as_deref_mut() else {
            continue;
        };
        if function.pseudo_binding_prologues_installed {
            return Err(Error::internal(
                "pseudo-binding prologues were installed more than once",
            ));
        }
        let mut prefix = Vec::new();
        if let Some(local) = function.home_object_local {
            let v = function.fresh_vreg();
            prefix.push(HirInsn::new(v, None, HirOp::HomeObject));
            prefix.push(HirInsn::new(
                VReg::NONE,
                None,
                HirOp::PutLocal {
                    local,
                    val: v,
                    check: false,
                },
            ));
        }
        if let Some(local) = function.active_function_local {
            let v = function.fresh_vreg();
            prefix.push(HirInsn::new(v, None, HirOp::ActiveFunction));
            prefix.push(HirInsn::new(
                VReg::NONE,
                None,
                HirOp::PutLocal {
                    local,
                    val: v,
                    check: false,
                },
            ));
        }
        if let Some(local) = function.new_target_local {
            let v = function.fresh_vreg();
            prefix.push(HirInsn::new(v, None, HirOp::NewTarget));
            prefix.push(HirInsn::new(
                VReg::NONE,
                None,
                HirOp::PutLocal {
                    local,
                    val: v,
                    check: false,
                },
            ));
        }
        if let Some(local) = function
            .this_local
            .filter(|_| !function.derived_class_constructor)
        {
            let v = function.fresh_vreg();
            prefix.push(HirInsn::new(v, None, HirOp::This));
            prefix.push(HirInsn::new(
                VReg::NONE,
                None,
                HirOp::PutLocal {
                    local,
                    val: v,
                    check: false,
                },
            ));
        }
        if !prefix.is_empty() {
            let entry = &mut function.blocks[BlockId::ENTRY.index()].ops;
            entry.splice(0..0, prefix);
        }
        function.pseudo_binding_prologues_installed = true;
    }
    Ok(())
}

pub(super) const fn function_owns_pseudo_binding(
    kind: FunctionKind,
    pseudo: PseudoBinding,
) -> bool {
    match pseudo {
        PseudoBinding::HomeObject | PseudoBinding::ActiveFunction => {
            matches!(kind, FunctionKind::Method)
        }
        PseudoBinding::This => matches!(
            kind,
            FunctionKind::Script
                | FunctionKind::Module
                | FunctionKind::Ordinary
                | FunctionKind::Method
                | FunctionKind::Eval(EvalKind::Indirect)
        ),
        PseudoBinding::NewTarget => {
            matches!(kind, FunctionKind::Ordinary | FunctionKind::Method)
        }
    }
}

pub(super) fn find_or_create_own_pseudo_binding(
    tree: &mut HirTree,
    function_id: FunctionId,
    pseudo: PseudoBinding,
    span: Span,
) -> Result<Option<ResolvedBinding>, Error> {
    let name = lookup_interned_name(tree, pseudo.name())?;
    let function = tree.func(function_id);
    if let Some(binding) = function.binding_from_scope(function.var_scope, name) {
        let derived_this = pseudo == PseudoBinding::This
            && function.super_call_allowed
            && binding.kind == (BindingKind::Lexical { is_const: false });
        if binding.kind != BindingKind::Normal && !derived_this {
            return Err(Error::internal(
                "pseudo binding has non-ordinary binding metadata",
            ));
        }
        return Ok(Some(binding));
    }
    if !function_owns_pseudo_binding(function.kind, pseudo) {
        return Ok(None);
    }

    let function = tree.func_mut(function_id);
    if function.locals.len() >= MAX_LOCAL_VARIABLES {
        return Err(Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span));
    }
    let index = u16::try_from(function.locals.len())
        .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
    let slot = match pseudo {
        PseudoBinding::HomeObject => {
            function.needs_home_object = true;
            &mut function.home_object_local
        }
        PseudoBinding::ActiveFunction => &mut function.active_function_local,
        PseudoBinding::This => &mut function.this_local,
        PseudoBinding::NewTarget => &mut function.new_target_local,
    };
    if slot.replace(index).is_some() {
        return Err(Error::internal(
            "pseudo local metadata was allocated more than once",
        ));
    }
    function.locals.push(name);
    let kind = if pseudo == PseudoBinding::This && function.derived_class_constructor {
        BindingKind::Lexical { is_const: false }
    } else {
        BindingKind::Normal
    };
    function.add_binding(
        function.var_scope,
        function.var_scope,
        name,
        BindingStorage::Local(index),
        kind,
        None,
    );
    Ok(Some(ResolvedBinding {
        storage: BindingStorage::Local(index),
        kind,
    }))
}
