//! Public class-field aggregate initializer lowering into Register HIR.

use super::ClassPropertyKey;
use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::hir::{
    BlockId, ClassInitItem, ClassInitializerKind, FunctionBodyKind, FunctionHirOptions, FunctionId,
    FunctionKind, FunctionSourceInfo, HirConstant, HirOp, HirTerminator, IdentAccess, ParentLink,
    SuperCapabilities, VReg,
};
use crate::engine::compiler::lexer::{LexContext, Punctuator, Span};
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::source_offset;
use crate::engine::value::{JsString, PrimitiveValue as Value};

#[derive(Clone, Debug, Default)]
pub(super) struct ClassElementState {
    instance_initializer: Option<FunctionId>,
    static_initializer: Option<FunctionId>,
    instance_computed_count: usize,
    static_computed_count: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ClassFieldInitializerParent {
    pub(super) function: FunctionId,
    lex_context: LexContext,
}

impl<'source> Parser<'source> {
    fn class_field_initializer_lex_context(mut context: LexContext) -> LexContext {
        context.strict = true;
        context.generator = false;
        context.async_function = false;
        context
    }

    pub(super) fn enter_class_field_initializer(
        &mut self,
        child: FunctionId,
    ) -> ClassFieldInitializerParent {
        let parent = ClassFieldInitializerParent {
            function: self.current_function,
            lex_context: self.lexer.context(),
        };
        self.current_function = child;
        self.set_future_lex_context(Self::class_field_initializer_lex_context(
            parent.lex_context,
        ));
        parent
    }

    pub(super) fn leave_class_field_initializer(&mut self, parent: ClassFieldInitializerParent) {
        self.current_function = parent.function;
        self.set_future_lex_context(parent.lex_context);
    }

    pub(super) fn ensure_class_initializer(
        &mut self,
        elements: &mut ClassElementState,
        is_static: bool,
        span: Span,
    ) -> Result<FunctionId, Error> {
        let existing = if is_static {
            elements.static_initializer
        } else {
            elements.instance_initializer
        };
        if let Some(existing) = existing {
            return Ok(existing);
        }

        if self.is_single_function() {
            let (child, _) = self.next_skipped_child()?;
            if is_static {
                elements.static_initializer = Some(child);
            } else {
                elements.instance_initializer = Some(child);
            }
            return Ok(child);
        }

        let parent = self.current_function;
        let child = self.functions.len();
        let definition_scope = self.current_ir().context.current_scope;
        let initializer_name = if is_static {
            self.names.intern("<class_static_init>")
        } else {
            self.names.intern("<class_fields_init>")
        };
        let source_info = FunctionSourceInfo {
            span,
            definition: source_offset(span)?,
            range: None,
        };
        let hir_options = FunctionHirOptions {
            function_name: Some(initializer_name),
            private_name_binding: false,
            class_constructor: false,
            derived_class_constructor: false,
            parameters: Vec::new(),
            defined_argument_count: 0,
            has_simple_parameter_list: true,
            rest_parameter: None,
            strict: true,
            super_capabilities: SuperCapabilities::PROPERTY,
        };
        let builder = if self.is_summary() {
            FunctionBuilder::new_summary(
                Some(ParentLink {
                    function: parent,
                    definition_scope,
                }),
                FunctionKind::Method,
                source_info,
                hir_options,
                &mut self.names,
                FunctionBodyKind::ClassInitializer {
                    is_static,
                    items: Vec::new(),
                },
            )?
        } else {
            FunctionBuilder::new(
                Some(ParentLink {
                    function: parent,
                    definition_scope,
                }),
                FunctionKind::Method,
                source_info,
                hir_options,
                &mut self.names,
            )?
        };
        self.functions.push(builder);
        self.record_direct_child(parent, child);
        self.functions[child].class_initializer_kind = Some(if is_static {
            ClassInitializerKind::StaticElements
        } else {
            ClassInitializerKind::InstanceFields
        });
        self.functions[child].arguments_forbidden = true;
        self.functions[child].needs_home_object = true;
        if is_static {
            elements.static_initializer = Some(child);
        } else {
            elements.instance_initializer = Some(child);
        }
        Ok(child)
    }

    pub(super) fn parse_public_class_field(
        &mut self,
        elements: &mut ClassElementState,
        is_static: bool,
        key: ClassPropertyKey,
        span: Span,
    ) -> Result<(), Error> {
        if matches!(&key, ClassPropertyKey::Fixed { value }
            if *value == JsString::from_static("constructor")
                || *value == JsString::from_static("prototype"))
        {
            return Err(self.syntax_here("invalid field name"));
        }

        let child = self.ensure_class_initializer(elements, is_static, span)?;
        let computed_binding = match &key {
            ClassPropertyKey::Fixed { .. } => None,
            ClassPropertyKey::Computed(key_val) => {
                let count = if is_static {
                    &mut elements.static_computed_count
                } else {
                    &mut elements.instance_computed_count
                };
                let hidden = if is_static {
                    format!("<static_computed_field>{count}")
                } else {
                    format!("<computed_field>{count}")
                };
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| Error::new(ErrorKind::JsInternal, "too many class fields"))?;
                let hidden = self.intern_name(&hidden);
                self.register_lexical_binding(hidden, span, self.current().span, true, false)?;
                let scope = self.current_ir().context.current_scope;
                self.emit_ident_write(
                    hidden,
                    span,
                    scope,
                    IdentAccess::Initialize,
                    *key_val,
                    None,
                )?;
                Some(hidden)
            }
            ClassPropertyKey::Private { .. } => {
                unreachable!("private field reached public field lowering")
            }
        };

        if self.is_single_function() {
            if self.consume_punctuator(Punctuator::Equal)? {
                let resume = self.next_skipped_class_init()?;
                self.restore_checkpoint(resume)?;
            }
            self.anonymous_function_definition = None;
            return self.consume_statement_terminator();
        }

        let parent = self.enter_class_field_initializer(child);
        let (_, this_v) = self.emit_val_op_at(HirOp::This, None);
        let computed_key_v = if let Some(hidden) = computed_binding {
            let scope = self.current_ir().context.current_scope;
            Some(
                self.emit_unresolved_ident(
                    hidden,
                    span,
                    scope,
                    IdentAccess::Get,
                    VReg::NONE,
                    VReg::NONE,
                    None,
                )?
                .1,
            )
        } else {
            None
        };
        let held_depth = if computed_key_v.is_some() { 2 } else { 1 };
        self.add_compat_depth(held_depth);

        let mut init_checkpoint = None;
        let val = if self.consume_punctuator(Punctuator::Equal)? {
            if self.is_summary() {
                init_checkpoint = Some(self.checkpoint());
            }
            self.parse_assignment()?;
            if self.is_summary() {
                let resume = self.checkpoint();
                self.record_skipped_class_init(parent.function, resume);
            }
            self.pop_val()?
        } else {
            self.anonymous_function_definition = None;
            self.emit_val_op_at(HirOp::Undefined, None).1
        };

        let anonymous = self.take_anonymous_function_definition();
        match key {
            ClassPropertyKey::Fixed { value } => {
                if self.is_summary()
                    && let Some(outline) = self.functions[child].hir.outline.as_deref_mut()
                    && let FunctionBodyKind::ClassInitializer { items, .. } = &mut outline.body_kind
                {
                    items.push(ClassInitItem::PublicFixed {
                        value: value.clone(),
                        init: init_checkpoint,
                        span,
                    });
                }
                let key_const = self.add_constant(HirConstant::Primitive(Value::String(value)))?;
                if let Some(definition) = anonymous {
                    self.emit_anonymous_set_name_fixed(definition, val, key_const)?;
                }
                self.emit_void_at(
                    HirOp::DefineField {
                        obj: this_v,
                        name: key_const,
                        val,
                    },
                    None,
                );
            }
            ClassPropertyKey::Computed(_) => {
                if self.is_summary()
                    && let Some(hidden_name) = computed_binding
                    && let Some(outline) = self.functions[child].hir.outline.as_deref_mut()
                    && let FunctionBodyKind::ClassInitializer { items, .. } = &mut outline.body_kind
                {
                    items.push(ClassInitItem::PublicComputed {
                        hidden_name,
                        init: init_checkpoint,
                        span,
                    });
                }
                let key_v = computed_key_v
                    .ok_or_else(|| Error::internal("computed field lost its hidden key"))?;
                if let Some(definition) = anonymous {
                    self.emit_anonymous_set_name_computed(definition, val, key_v)?;
                }
                self.emit_void_at(
                    HirOp::DefineElem {
                        obj: this_v,
                        key: key_v,
                        val,
                    },
                    None,
                );
            }
            ClassPropertyKey::Private { .. } => {
                unreachable!("private field reached public field lowering")
            }
        }
        self.sub_compat_depth(held_depth);
        self.leave_class_field_initializer(parent);
        self.anonymous_function_definition = None;
        self.consume_statement_terminator()
    }

    pub(super) fn finish_class_instance_initializer(
        &mut self,
        ctor: VReg,
        proto: VReg,
        elements: &mut ClassElementState,
    ) -> Result<(), Error> {
        let Some(child) = elements.instance_initializer.take() else {
            return Ok(());
        };
        if !self.is_single_function() {
            let parent = self.current_function;
            self.current_function = child;
            let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
            self.terminate(HirTerminator::Return(undef), None);
            self.current_function = parent;
        }
        let constant = self.add_constant(HirConstant::Child(child))?;
        let (_, init) = self.emit_val_op_at(HirOp::MakeClosure(constant), None);
        self.emit_void_at(HirOp::InstallFields { ctor, proto, init }, None);
        Ok(())
    }

    pub(super) fn finish_class_static_initializer(
        &mut self,
        ctor: VReg,
        elements: &mut ClassElementState,
    ) -> Result<Option<(BlockId, usize, VReg)>, Error> {
        let Some(child) = elements.static_initializer.take() else {
            return Ok(None);
        };
        if !self.is_single_function() {
            let parent = self.current_function;
            self.current_function = child;
            let (_, undef) = self.emit_val_op_at(HirOp::Undefined, None);
            self.terminate(HirTerminator::Return(undef), None);
            self.current_function = parent;
        }
        let constant = self.add_constant(HirConstant::Child(child))?;
        let bb = self.current_block();
        let start = self.current_op_len();
        let (_, init) = self.emit_val_op_at(HirOp::MakeClosure(constant), None);
        self.emit_void_at(HirOp::RunStaticInit { ctor, init }, None);
        Ok(Some((bb, start, ctor)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_initializer_context_preserves_module_but_resets_outer_function_kind() {
        let parent = LexContext {
            strict: false,
            module: true,
            generator: true,
            async_function: true,
        };
        assert_eq!(
            Parser::<'static>::class_field_initializer_lex_context(parent),
            LexContext {
                strict: true,
                module: true,
                generator: false,
                async_function: false,
            }
        );
    }
}
