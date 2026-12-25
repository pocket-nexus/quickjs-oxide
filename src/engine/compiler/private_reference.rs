//! Class-private data-field references and late lexical resolution on Register HIR.

use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    FunctionId, HirOp, HirTree, PrivateAccess, PrivateSource, VReg,
};
use crate::engine::compiler::lexer::{Keyword, LexicalGoal, Span, TokenKind};
use crate::engine::compiler::model::bindings::{
    BindingKind, BindingStorage, ResolvedBinding, binding_kinds_compatible,
};
use crate::engine::compiler::model::scope::ScopeId;
use crate::engine::compiler::names::{NameId, NameTable};
use crate::engine::compiler::parser::context::{InMode, Parser};
use crate::engine::compiler::parser::diagnostics::{
    lex_error, source_offset, syntax_atom_error_without_span,
};
use crate::engine::compiler::resolution::{capture_binding_path, ensure_string_constant};
use crate::source::SourceOffset;

/// Intern the synthetic `#name<set>` binding key.
pub(super) fn private_setter_binding_name(names: &mut NameTable, name: NameId) -> NameId {
    let text = names.name(name);
    let mut binding = String::with_capacity(text.len().saturating_add(5));
    binding.push_str(text);
    binding.push_str("<set>");
    names.intern(&binding)
}

impl<'source> Parser<'source> {
    pub(super) fn emit_private_field_get(
        &mut self,
        obj: VReg,
        name: NameId,
        span: Span,
        site: SourceOffset,
    ) -> Result<(usize, VReg), Error> {
        let scope = self.current_ir().context.current_scope;
        self.emit_unresolved_private(
            name,
            span,
            scope,
            PrivateAccess::Get,
            obj,
            VReg::NONE,
            Some(site),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_private_field_operation(
        &mut self,
        name: NameId,
        span: Span,
        scope: ScopeId,
        access: PrivateAccess,
        obj: VReg,
        val: VReg,
        site: SourceOffset,
    ) -> Result<(usize, VReg), Error> {
        self.emit_unresolved_private(name, span, scope, access, obj, val, Some(site))
    }

    pub(super) fn parse_private_in_head(&mut self) -> Result<bool, Error> {
        if self.in_mode == InMode::Disallow {
            return Ok(false);
        }
        if !matches!(self.current().kind, TokenKind::PrivateIdentifier(_)) {
            return Ok(false);
        }

        let mut lexer = self.lexer.clone();
        lexer.seek(self.current().span.end);
        let next = self
            .probe_token(&mut lexer, LexicalGoal::Div)
            .map_err(lex_error)?;
        if !matches!(next.kind, TokenKind::Keyword(Keyword::In)) {
            return Ok(false);
        }

        let token = *self.current();
        let TokenKind::PrivateIdentifier(identifier) = token.kind else {
            unreachable!("private-in probe changed the current token")
        };
        let name = self.intern_private_identifier(&identifier);
        let scope = self.current_ir().context.current_scope;
        self.advance()?;
        if !matches!(self.current().kind, TokenKind::Keyword(Keyword::In)) {
            return Err(Error::internal(
                "private-in lookahead disagreed with the parser",
            ));
        }
        self.advance()?;
        self.parse_shift()?;
        let obj = self.pop_val()?;
        let (_, dst) = self.emit_private_field_operation(
            name,
            token.span,
            scope,
            PrivateAccess::In,
            obj,
            VReg::NONE,
            source_offset(token.span)?,
        )?;
        self.push_val(dst);
        self.anonymous_function_definition = None;
        Ok(true)
    }
}

#[derive(Clone, Copy, Debug)]
struct PrivateBindingResolution {
    kind: BindingKind,
    source: PrivateSource,
}

fn resolve_private_binding(
    tree: &mut HirTree,
    consuming_function: FunctionId,
    use_scope: ScopeId,
    name: NameId,
) -> Result<Option<PrivateBindingResolution>, Error> {
    let mut owner = consuming_function;
    let mut scope = use_scope;

    loop {
        loop {
            let (parent, exact) = {
                let function = tree.func(owner);
                let current = function
                    .scopes
                    .get(scope.index())
                    .ok_or_else(|| Error::internal("private-name use scope is out of bounds"))?;
                let exact = current
                    .binding_named(name, &function.bindings)
                    .and_then(|binding| function.bindings.get(binding.0))
                    .map(|binding| ResolvedBinding {
                        storage: binding.storage,
                        kind: binding.kind,
                    });
                (current.parent, exact)
            };

            if let Some(binding) = exact {
                if !matches!(
                    binding.kind,
                    BindingKind::PrivateField { .. }
                        | BindingKind::PrivateMethod { .. }
                        | BindingKind::PrivateGetter { .. }
                        | BindingKind::PrivateSetter { .. }
                        | BindingKind::PrivateGetterSetter { .. }
                ) {
                    return Err(Error::internal(
                        "private spelling resolved to a non-private binding",
                    ));
                }
                let source = if owner == consuming_function {
                    match binding.storage {
                        BindingStorage::Local(index) => PrivateSource::Local(index),
                        BindingStorage::Argument(_)
                        | BindingStorage::Module(_)
                        | BindingStorage::Global => {
                            return Err(Error::internal(
                                "private name occupied non-lexical storage",
                            ));
                        }
                    }
                } else {
                    let (index, kind) = capture_binding_path(
                        tree,
                        owner,
                        consuming_function,
                        binding,
                        name,
                        true,
                        false,
                    )?;
                    if !binding_kinds_compatible(kind, binding.kind) {
                        return Err(Error::internal(
                            "private-name closure relay changed binding kind",
                        ));
                    }
                    PrivateSource::Capture(index)
                };
                return Ok(Some(PrivateBindingResolution {
                    kind: binding.kind,
                    source,
                }));
            }

            let Some(parent) = parent else {
                break;
            };
            scope = parent;
        }

        let Some(parent) = tree.func(owner).parent else {
            break;
        };
        owner = parent.function;
        scope = parent.definition_scope;
    }

    Ok(None)
}

fn private_readonly_op(
    tree: &mut HirTree,
    consuming_function: FunctionId,
    name: NameId,
) -> Result<HirOp, Error> {
    let text = tree.names.js_string(name)?;
    let name_const = ensure_string_constant(tree.func_mut(consuming_function), text)?;
    Ok(HirOp::ThrowConstAssign(name_const))
}

/// Resolve a popped tentative LHS private field read (for example `o.#a = rhs`,
/// `({ a: o.#a } = rhs)`, or `for (o.#a of rhs)`) for existence and
/// capture-slot allocation order without emitting a HIR op or interning
/// throw-message constants, matching `resolve_outline_tree`'s encounter order.
pub(super) fn resolve_private_field_reference_only(
    tree: &mut HirTree,
    consuming_function: FunctionId,
    use_scope: ScopeId,
    name: NameId,
) -> Result<(), Error> {
    if resolve_private_binding(tree, consuming_function, use_scope, name)?.is_none() {
        return Err(syntax_atom_error_without_span(
            "undefined private field '",
            tree.names.name(name),
            "'",
        )?);
    }
    Ok(())
}

pub(super) fn resolve_private_field_operation(
    tree: &mut HirTree,
    consuming_function: FunctionId,
    use_scope: ScopeId,
    name: NameId,
    access: PrivateAccess,
    obj: VReg,
    val: VReg,
) -> Result<HirOp, Error> {
    let Some(primary) = resolve_private_binding(tree, consuming_function, use_scope, name)? else {
        return Err(syntax_atom_error_without_span(
            "undefined private field '",
            tree.names.name(name),
            "'",
        )?);
    };

    let op = match (primary.kind, access) {
        (
            BindingKind::PrivateField { .. }
            | BindingKind::PrivateMethod { .. }
            | BindingKind::PrivateGetter { .. }
            | BindingKind::PrivateGetterSetter { .. },
            PrivateAccess::Get,
        ) => HirOp::GetPrivate {
            obj,
            source: primary.source,
        },
        (BindingKind::PrivateSetter { .. }, PrivateAccess::Get) => {
            private_readonly_op(tree, consuming_function, name)?
        }
        (BindingKind::PrivateField { .. }, PrivateAccess::Put) => HirOp::PutPrivate {
            obj,
            val,
            source: primary.source,
        },
        (
            BindingKind::PrivateSetter { .. } | BindingKind::PrivateGetterSetter { .. },
            PrivateAccess::Put,
        ) => {
            let setter_name = private_setter_binding_name(&mut tree.names, name);
            let setter = resolve_private_binding(tree, consuming_function, use_scope, setter_name)?
                .ok_or_else(|| Error::internal("private setter binding is missing"))?;
            if !matches!(setter.kind, BindingKind::PrivateSetter { .. }) {
                return Err(Error::internal(
                    "private setter binding has the wrong capability kind",
                ));
            }
            HirOp::PutPrivate {
                obj,
                val,
                source: setter.source,
            }
        }
        (
            BindingKind::PrivateMethod { .. } | BindingKind::PrivateGetter { .. },
            PrivateAccess::Put,
        ) => private_readonly_op(tree, consuming_function, name)?,
        (BindingKind::PrivateField { .. }, PrivateAccess::Define) => HirOp::DefinePrivate {
            obj,
            val,
            source: primary.source,
        },
        (
            BindingKind::PrivateMethod { .. }
            | BindingKind::PrivateGetter { .. }
            | BindingKind::PrivateSetter { .. }
            | BindingKind::PrivateGetterSetter { .. },
            PrivateAccess::Define,
        ) => {
            return Err(Error::internal(
                "private callable reached data-field definition lowering",
            ));
        }
        (
            BindingKind::PrivateField { .. }
            | BindingKind::PrivateMethod { .. }
            | BindingKind::PrivateGetter { .. }
            | BindingKind::PrivateGetterSetter { .. },
            PrivateAccess::In,
        ) => HirOp::PrivateIn {
            obj,
            source: primary.source,
        },
        (BindingKind::PrivateSetter { .. }, PrivateAccess::In) => {
            let setter_name = private_setter_binding_name(&mut tree.names, name);
            let setter = resolve_private_binding(tree, consuming_function, use_scope, setter_name)?
                .ok_or_else(|| Error::internal("private setter binding is missing"))?;
            HirOp::PrivateIn {
                obj,
                source: setter.source,
            }
        }
        (
            BindingKind::Normal | BindingKind::Lexical { .. } | BindingKind::FunctionName { .. },
            _,
        ) => {
            return Err(Error::internal(
                "private spelling resolved to a non-private binding",
            ));
        }
    };
    Ok(op)
}
