//! Static initialization block lowering into Register HIR.

use super::ClassElementState;
use crate::engine::api::error::Error;
use crate::engine::compiler::hir::{
    ClassInitItem, ClassInitializerKind, FunctionBodyKind, FunctionHirOptions, FunctionKind,
    FunctionSourceInfo, HirConstant, HirOp, ParentLink, SuperCapabilities,
};
use crate::engine::compiler::lexer::{Punctuator, Span};
use crate::engine::compiler::parser::builder::FunctionBuilder;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::parser::diagnostics::source_offset;

impl<'source> Parser<'source> {
    pub(super) fn parse_class_static_block(
        &mut self,
        elements: &mut ClassElementState,
        span: Span,
    ) -> Result<(), Error> {
        let outer = self.current_function;
        let aggregate = self.ensure_class_initializer(elements, true, span)?;
        if self.is_single_function() {
            let resume = self.next_skipped_class_init()?;
            self.restore_checkpoint(resume)?;
            self.anonymous_function_definition = None;
            return Ok(());
        }
        let child = self.functions.len();
        let definition_scope = self.functions[aggregate].context.current_scope;
        let block_name = self.names.intern("<class_static_block>");
        let parent_context = self.lexer.context();
        let source_info = FunctionSourceInfo {
            span,
            definition: source_offset(span)?,
            range: None,
        };
        let hir_options = FunctionHirOptions {
            function_name: Some(block_name),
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
            let entry = self.checkpoint();
            FunctionBuilder::new_summary(
                Some(ParentLink {
                    function: aggregate,
                    definition_scope,
                }),
                FunctionKind::Method,
                source_info,
                hir_options,
                &mut self.names,
                FunctionBodyKind::StaticBlock {
                    entry,
                    span,
                    parent_context,
                },
            )?
        } else {
            FunctionBuilder::new(
                Some(ParentLink {
                    function: aggregate,
                    definition_scope,
                }),
                FunctionKind::Method,
                source_info,
                hir_options,
                &mut self.names,
            )?
        };
        self.functions.push(builder);
        self.record_direct_child(aggregate, child);
        if self.is_summary()
            && let Some(outline) = self.functions[aggregate].hir.outline.as_deref_mut()
            && let FunctionBodyKind::ClassInitializer { items, .. } = &mut outline.body_kind
        {
            items.push(ClassInitItem::StaticBlock { child });
        }
        self.functions[child].class_initializer_kind = Some(ClassInitializerKind::StaticBlock);
        self.functions[child].arguments_forbidden = true;
        self.functions[child].needs_home_object = true;

        self.current_function = child;
        let mut block_context = parent_context;
        block_context.async_function = true;
        self.set_future_lex_context(block_context);
        self.expect_punctuator(Punctuator::LeftBrace)?;
        self.parse_function_body()?;
        let closing = self.current().span;
        self.relex_current_with_context(parent_context)?;
        self.expect_punctuator(Punctuator::RightBrace)?;
        self.functions[child].source.range = Some(source_offset(span)?..source_offset(closing)?);
        if self.is_summary() {
            let resume = self.checkpoint();
            if let Some(outline) = self.functions[child].hir.outline.as_deref_mut() {
                outline.resume_checkpoint = Some(resume);
            }
            self.record_skipped_class_init(outer, resume);
        }

        self.current_function = aggregate;
        let constant = self.add_constant(HirConstant::Child(child))?;
        let (_, block_closure) = self.emit_val_op_at(HirOp::MakeClosure(constant), None);
        self.emit_void_at(HirOp::CallStaticBlock(block_closure), None);
        self.current_function = outer;
        self.anonymous_function_definition = None;
        Ok(())
    }
}
