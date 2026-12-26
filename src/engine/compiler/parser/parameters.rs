//! Formal parameter bindings and initializer environments emitting Register HIR.

use crate::engine::api::error::{Error, ErrorKind};
use crate::engine::compiler::MAX_LOCAL_VARIABLES;
use crate::engine::compiler::hir::{
    BlockId, CmpOp, FunctionKind, HirConstant, HirInsn, HirOp, HirParameterPatternBinding,
    HirTerminator, VReg, VRegRange,
};
use crate::engine::compiler::lexer::{Punctuator, Span};
use crate::engine::compiler::model::bindings::{BindingKind, BindingStorage};
use crate::engine::compiler::model::scope::{IrScope, ScopeId, ScopeKind};
use crate::engine::compiler::names::NameId;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::value::{JsString, PrimitiveValue as Value};

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn append_identifier_parameter(
        &mut self,
        name: NameId,
        span: Span,
    ) -> Result<u16, Error> {
        let function = self.current_ir_mut();
        if function.parameter_scope.is_some()
            && function
                .parameter_names
                .iter()
                .any(|parameter| parameter == &name)
        {
            return Err(Error::syntax(
                "duplicate parameter names not allowed in this context",
                span,
            ));
        }
        if function.parameters.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many arguments").with_span(span));
        }
        let index = u16::try_from(function.parameters.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
        function.parameters.push(Some(name));
        function.parameter_argument_locals.push(None);
        function.parameter_names.push(name);
        function.hir.add_binding(
            function.hir.var_scope,
            function.hir.var_scope,
            name,
            BindingStorage::Argument(index),
            BindingKind::Normal,
            None,
        );
        Ok(index)
    }

    pub(in crate::engine::compiler) fn append_pattern_parameter(
        &mut self,
        span: Span,
    ) -> Result<u16, Error> {
        let function = self.current_ir_mut();
        if function.parameters.len() >= MAX_LOCAL_VARIABLES {
            return Err(Error::new(ErrorKind::JsInternal, "too many arguments").with_span(span));
        }
        let index = u16::try_from(function.parameters.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
        function.parameters.push(None);
        function.parameter_argument_locals.push(None);
        function.has_simple_parameter_list = false;
        Ok(index)
    }

    pub(in crate::engine::compiler) fn activate_pattern_parameter_initialization(
        &mut self,
    ) -> Result<(), Error> {
        let function = self.current_ir_mut();
        if function.pattern_parameter_initialization {
            return Ok(());
        }
        if let Some(parameter_scope) = function.parameter_scope {
            if function.context.current_scope != parameter_scope {
                return Err(Error::internal(
                    "pattern parameter escaped its parameter environment",
                ));
            }
            function.pattern_parameter_initialization = true;
            return Ok(());
        }
        let body_scope = function.body_scope;
        let current_block = function.context.current_block;
        if !function.hir.is_summary() {
            let entry_ops = &mut function.hir.blocks[BlockId::ENTRY.index()].ops;
            if current_block != BlockId::ENTRY
                || entry_ops.len() != 1
                || entry_ops[0].op != HirOp::EnterScope(body_scope)
            {
                return Err(Error::internal(
                    "pattern parameter initialization started after function body bytecode",
                ));
            }
            entry_ops.clear();
        }
        function.context.current_scope = function.hir.var_scope;
        function.pattern_parameter_initialization = true;
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_pattern_parameter_binding(
        &mut self,
        name: NameId,
        declaration_span: Span,
        conflict_span: Span,
    ) -> Result<(), Error> {
        let expected_scope = self
            .current_ir()
            .parameter_scope
            .unwrap_or(self.current_ir().var_scope);
        if !self.current_ir().pattern_parameter_initialization
            || self.current_ir().context.current_scope != expected_scope
        {
            return Err(Error::internal(
                "pattern parameter binding escaped its initialization phase",
            ));
        }
        if self.current_ir().parameter_names.contains(&name) {
            return Err(Error::syntax(
                "duplicate parameter names not allowed in this context",
                conflict_span,
            ));
        }
        self.current_ir_mut().parameter_names.push(name);
        if self.current_ir().parameter_scope.is_none() {
            return self.register_var_binding(name, declaration_span, conflict_span);
        }

        let parameter_local = self.allocate_parameter_binding_local(name, declaration_span)?;
        self.current_ir_mut()
            .parameter_pattern_bindings
            .push(HirParameterPatternBinding {
                name,
                parameter_local,
                body_local: None,
                declaration_span,
            });
        Ok(())
    }

    pub(in crate::engine::compiler) fn allocate_parameter_binding_local(
        &mut self,
        name: NameId,
        span: Span,
    ) -> Result<u16, Error> {
        let function = self.current_ir_mut();
        let parameter_scope = function
            .parameter_scope
            .ok_or_else(|| Error::internal("parameter local has no parameter scope"))?;
        let local = if let Some(reserved) = function.parameter_local_reservation_count {
            let cell = function.parameter_locals.len();
            if cell >= reserved || function.locals.get(cell).is_none() {
                return Err(Error::internal(
                    "parameter binding exceeded its pre-scan reservation",
                ));
            }
            function.locals[cell] = name;
            u16::try_from(cell)
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?
        } else {
            if function.locals.len() >= MAX_LOCAL_VARIABLES {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables").with_span(span),
                );
            }
            let local = u16::try_from(function.locals.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
            function.locals.push(name);
            local
        };
        function.parameter_locals.push(local);
        function.hir.add_binding(
            parameter_scope,
            parameter_scope,
            name,
            BindingStorage::Local(local),
            BindingKind::Lexical { is_const: false },
            Some(span),
        );
        Ok(local)
    }

    pub(in crate::engine::compiler) fn allocate_parameter_local(
        &mut self,
        argument: u16,
        span: Span,
    ) -> Result<u16, Error> {
        let argument_index = usize::from(argument);
        let name = self
            .current_ir()
            .parameters
            .get(argument_index)
            .and_then(Clone::clone)
            .ok_or_else(|| Error::internal("parameter local referenced an unnamed argument"))?;
        if self
            .current_ir()
            .parameter_argument_locals
            .get(argument_index)
            .is_none_or(Option::is_some)
        {
            return Err(Error::internal(
                "parameter argument cell was allocated more than once",
            ));
        }
        let local = self.allocate_parameter_binding_local(name, span)?;
        self.current_ir_mut().parameter_argument_locals[argument_index] = Some(local);
        Ok(local)
    }

    pub(in crate::engine::compiler) fn activate_parameter_environment_from_scan(
        &mut self,
        bound_name_count: Option<usize>,
    ) -> Result<(), Error> {
        if self.current_ir().parameter_scope.is_some() {
            return Ok(());
        }
        if self.is_summary() {
            let param_scan = self.lookahead.get_mut().parameter_scan;
            if let Some((start, ctx, scan)) = param_scan
                && let Ok(start_u32) = u32::try_from(start)
                && let Some(outline) = self.current_ir().hir.outline.as_deref()
            {
                outline.set_entry_param_scan((start_u32, ctx, scan));
            }
        }
        let scan_span = self.current().span;
        let function = &mut self.functions[self.current_function];
        if !matches!(
            function.kind,
            FunctionKind::Ordinary | FunctionKind::Method | FunctionKind::Arrow
        ) || !function.parameters.is_empty()
            || !function.parameter_names.is_empty()
            || function.pattern_parameter_initialization
            || function.context.current_block != BlockId::ENTRY
            || (!function.hir.is_summary()
                && (function.hir.blocks[BlockId::ENTRY.index()].ops.len() != 1
                    || function.hir.blocks[BlockId::ENTRY.index()].ops[0].op
                        != HirOp::EnterScope(function.body_scope)))
        {
            return Err(Error::internal(
                "parameter environment pre-scan ran after formal parsing",
            ));
        }
        if let Some(bound_name_count) = bound_name_count {
            if !function.locals.is_empty()
                || bound_name_count > MAX_LOCAL_VARIABLES
                || function.parameter_local_reservation_count.is_some()
            {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables")
                        .with_span(scan_span),
                );
            }
            let reserved = self.names.intern("<parameter-reserved>");
            function.locals.resize(bound_name_count, reserved);
            function.parameter_local_reservation_count = Some(bound_name_count);
        }
        if !function.hir.is_summary() {
            function.hir.blocks[BlockId::ENTRY.index()].ops.clear();
        }
        let parameter_scope = ScopeId::new(function.scopes.len());
        function.scopes.push(IrScope {
            parent: None,
            kind: ScopeKind::Parameter,
            is_parameter_initializer: true,
            bindings: Vec::new(),
            bindings_by_name: Default::default(),
        });
        function.parameter_scope = Some(parameter_scope);
        function.context.current_scope = parameter_scope;
        if !function.hir.is_summary() {
            function.hir.blocks[BlockId::ENTRY.index()]
                .ops
                .push(HirInsn::new(
                    VReg::NONE,
                    None,
                    HirOp::EnterScope(parameter_scope),
                ));
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn activate_identifier_parameter_environment(
        &mut self,
        current: u16,
        span: Span,
    ) -> Result<u16, Error> {
        if self.current_ir().parameter_scope.is_some() {
            return self.allocate_parameter_local(current, span);
        }

        let parameter_count = {
            let function = self.current_ir_mut();
            if !matches!(
                function.kind,
                FunctionKind::Ordinary | FunctionKind::Method | FunctionKind::Arrow
            ) || usize::from(current) + 1 != function.parameters.len()
                || function.pattern_parameter_initialization
                || function.parameters.iter().any(Option::is_none)
                || function.context.current_block != BlockId::ENTRY
                || (!function.hir.is_summary()
                    && (function.hir.blocks[BlockId::ENTRY.index()].ops.len() != 1
                        || function.hir.blocks[BlockId::ENTRY.index()].ops[0].op
                            != HirOp::EnterScope(function.body_scope)))
            {
                return Err(Error::internal(
                    "parameter environment was activated after body bytecode",
                ));
            }
            if !function.hir.is_summary() {
                function.hir.blocks[BlockId::ENTRY.index()].ops.clear();
            }
            let parameter_scope = ScopeId::new(function.scopes.len());
            function.scopes.push(IrScope {
                parent: None,
                kind: ScopeKind::Parameter,
                is_parameter_initializer: true,
                bindings: Vec::new(),
                bindings_by_name: Default::default(),
            });
            function.parameter_scope = Some(parameter_scope);
            function.context.current_scope = parameter_scope;
            if !function.hir.is_summary() {
                function.hir.blocks[BlockId::ENTRY.index()]
                    .ops
                    .push(HirInsn::new(
                        VReg::NONE,
                        None,
                        HirOp::EnterScope(parameter_scope),
                    ));
            }
            function.parameters.len()
        };

        for argument in 0..parameter_count {
            let argument = u16::try_from(argument)
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
            let local = self.allocate_parameter_local(argument, span)?;
            if argument < current {
                let (_, arg_v) = self.emit_val_op_at(HirOp::GetArg(argument), None);
                self.emit_void_at(HirOp::InitLocal { local, val: arg_v }, None);
            }
        }
        self.current_ir()
            .parameter_argument_locals
            .get(usize::from(current))
            .copied()
            .flatten()
            .ok_or_else(|| Error::internal("current parameter local was not allocated"))
    }

    pub(in crate::engine::compiler) fn register_plain_identifier_parameter(
        &mut self,
        name: NameId,
        span: Span,
    ) -> Result<(), Error> {
        let argument = self.append_identifier_parameter(name, span)?;
        if self.current_ir().defined_argument_count == usize::from(argument) {
            self.current_ir_mut().defined_argument_count += 1;
        }
        if self.current_ir().parameter_scope.is_some() {
            let local = self.allocate_parameter_local(argument, span)?;
            let (_, arg_v) = self.emit_val_op_at(HirOp::GetArg(argument), None);
            self.emit_void_at(HirOp::InitLocal { local, val: arg_v }, None);
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn parse_default_identifier_parameter(
        &mut self,
        name: NameId,
        span: Span,
    ) -> Result<(), Error> {
        let argument = self.append_identifier_parameter(name, span)?;
        self.current_ir_mut().has_simple_parameter_list = false;
        let local = self.activate_identifier_parameter_environment(argument, span)?;

        self.expect_punctuator(Punctuator::Equal)?;
        let (_, arg_v) = self.emit_val_op_at(HirOp::GetArg(argument), None);
        let (_, undef_v) = self.emit_val_op_at(HirOp::Undefined, None);
        let (_, is_undef) = self.emit_val_op_at(
            HirOp::Compare {
                op: CmpOp::StrictEq,
                lhs: arg_v,
                rhs: undef_v,
            },
            None,
        );
        let default_bb = self.alloc_block();
        let join_bb = self.alloc_block();
        let final_v = self.current_ir_mut().hir.add_block_param(join_bb);
        let keep_args = self.current_ir_mut().hir.push_args(&[arg_v]);
        self.terminate(
            HirTerminator::Branch {
                cond: is_undef,
                then_block: default_bb,
                then_args: VRegRange::EMPTY,
                else_block: join_bb,
                else_args: keep_args,
            },
            None,
        );

        self.switch_to_block(default_bb);
        self.anonymous_function_definition = None;
        self.parse_assignment_allow_in()?;
        let def_v = self.pop_val()?;
        if let Some(definition) = self.take_anonymous_function_definition() {
            let js_name = JsString::try_from_utf8(self.names.name(name))?;
            let name_const = self.add_constant(HirConstant::Primitive(Value::String(js_name)))?;
            self.emit_anonymous_set_name_fixed(definition, def_v, name_const)?;
        }
        self.emit_void_at(
            HirOp::PutArg {
                arg: argument,
                val: def_v,
            },
            None,
        );
        self.seal_with_goto(join_bb, &[def_v]);

        self.switch_to_block(join_bb);
        self.emit_void_at(
            HirOp::InitLocal {
                local,
                val: final_v,
            },
            None,
        );
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_rest_identifier_parameter(
        &mut self,
        name: NameId,
        span: Span,
    ) -> Result<(), Error> {
        let argument = self.append_identifier_parameter(name, span)?;
        self.current_ir_mut().has_simple_parameter_list = false;
        self.current_ir_mut().rest_parameter = Some(argument);
        if self.current_ir().parameter_scope.is_some() {
            let local = self.allocate_parameter_local(argument, span)?;
            let (_, rest_v) = self.emit_val_op_at(HirOp::Rest(argument), None);
            self.emit_void_at(
                HirOp::PutArg {
                    arg: argument,
                    val: rest_v,
                },
                None,
            );
            self.emit_void_at(HirOp::InitLocal { local, val: rest_v }, None);
        } else if self.current_ir().pattern_parameter_initialization {
            let (_, rest_v) = self.emit_val_op_at(HirOp::Rest(argument), None);
            self.emit_void_at(
                HirOp::PutArg {
                    arg: argument,
                    val: rest_v,
                },
                None,
            );
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn register_rest_pattern_parameter(
        &mut self,
    ) -> Result<u16, Error> {
        let function = self.current_ir_mut();
        if !function.pattern_parameter_initialization
            || function.rest_parameter.is_some()
            || function.rest_pattern_start.is_some()
        {
            return Err(Error::internal(
                "rest BindingPattern has malformed formal metadata",
            ));
        }
        let start = u16::try_from(function.parameters.len())
            .map_err(|_| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
        function.has_simple_parameter_list = false;
        function.rest_pattern_start = Some(start);
        Ok(start)
    }

    pub(in crate::engine::compiler) fn finish_pattern_parameter_length(
        &mut self,
        argument: u16,
        has_initializer: bool,
    ) -> Result<(), Error> {
        let function = self.current_ir_mut();
        if !has_initializer && function.defined_argument_count == usize::from(argument) {
            function.defined_argument_count = function
                .defined_argument_count
                .checked_add(1)
                .ok_or_else(|| Error::new(ErrorKind::JsInternal, "too many arguments"))?;
        }
        Ok(())
    }

    pub(in crate::engine::compiler) fn allocate_parameter_pattern_body_bindings(
        &mut self,
    ) -> Result<Vec<(u16, u16)>, Error> {
        let function = self.current_ir_mut();
        let mut copies = Vec::with_capacity(function.parameter_pattern_bindings.len());
        for binding_index in 0..function.parameter_pattern_bindings.len() {
            let (name, parameter_local, declaration_span) = {
                let binding = &function.parameter_pattern_bindings[binding_index];
                (
                    binding.name,
                    binding.parameter_local,
                    binding.declaration_span,
                )
            };
            if function
                .binding_in_scope(function.hir.var_scope, name)
                .is_some()
            {
                return Err(Error::internal(
                    "parameter pattern body binding already exists",
                ));
            }
            if function.locals.len() >= MAX_LOCAL_VARIABLES {
                return Err(
                    Error::new(ErrorKind::JsInternal, "too many local variables")
                        .with_span(declaration_span),
                );
            }
            let body_local = u16::try_from(function.locals.len())
                .map_err(|_| Error::new(ErrorKind::JsInternal, "too many local variables"))?;
            function.locals.push(name);
            function.hir.add_binding(
                function.hir.var_scope,
                function.hir.var_scope,
                name,
                BindingStorage::Local(body_local),
                BindingKind::Normal,
                Some(declaration_span),
            );
            function.parameter_pattern_bindings[binding_index].body_local = Some(body_local);
            copies.push((parameter_local, body_local));
        }
        Ok(copies)
    }

    pub(in crate::engine::compiler) fn finish_identifier_parameter_environment(
        &mut self,
    ) -> Result<(), Error> {
        if let Some(parameter_scope) = self.current_ir().parameter_scope {
            if self.current_ir().context.current_scope != parameter_scope {
                return Err(Error::internal(
                    "parameter environment finished with unbalanced parser state",
                ));
            }
            let copies = self.allocate_parameter_pattern_body_bindings()?;
            for (parameter_local, body_local) in copies.into_iter().rev() {
                let (_, v) = self.emit_val_op_at(
                    HirOp::GetLocal {
                        local: parameter_local,
                        check: true,
                    },
                    None,
                );
                self.emit_void_at(
                    HirOp::PutLocal {
                        local: body_local,
                        val: v,
                        check: false,
                    },
                    None,
                );
            }
            self.emit_void_at(HirOp::ParameterInitializationEnd, None);
            let body_scope = self.current_ir().body_scope;
            self.emit_void_at(HirOp::LeaveScope(parameter_scope), None);
            self.current_ir_mut().context.current_scope = body_scope;
            self.emit_void_at(HirOp::EnterScope(body_scope), None);
            return Ok(());
        }

        if self.current_ir().pattern_parameter_initialization {
            if self.current_ir().context.current_scope != self.current_ir().var_scope {
                return Err(Error::internal(
                    "pattern parameter initialization finished with unbalanced parser state",
                ));
            }
            let body_scope = self.current_ir().body_scope;
            self.emit_void_at(HirOp::ParameterInitializationEnd, None);
            self.current_ir_mut().context.current_scope = body_scope;
            self.emit_void_at(HirOp::EnterScope(body_scope), None);
        }
        Ok(())
    }
}
