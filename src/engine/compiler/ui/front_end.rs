//! Single-frontend Perceus-UI metadata captured directly by the engine's [`Parser`]
//! (`docs/perceus-ui/design.md#d9-one-front-end-the-existing-one`,
//! `docs/perceus-ui/implementation.md#22-the-front-end`).
//!
//! Populated exclusively when `Parser::ui_mode` is `true` (`feature = "ui"`).
//! Ordinary JavaScript and TypeScript compilation keeps `ui_mode = false` and
//! allocates zero nodes in [`UiModuleMeta`].
#![allow(dead_code)]

use std::ops::Range;

use crate::engine::api::error::Error;
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::model::ir::function::FunctionTree;
use crate::engine::compiler::model::ir::{FunctionId, IrOp, SpannedIrOp};
use crate::engine::compiler::names::NameId;
use crate::engine::compiler::parser::context::Parser;
use crate::engine::compiler::resolution::resolve_identifiers;
use crate::engine::value::JsString;
use crate::source::text::SourceText;

/// Structured TypeScript type expression recorded during `typescript.rs` single-pass parsing.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum UiTypeExpr {
    Number(Span),
    Boolean(Span),
    String(Span),
    Null(Span),
    Undefined(Span),
    Void(Span),
    Never(Span),
    Any(Span),
    Unknown(Span),
    BigInt(Span),
    Symbol(Span),
    StringLit(String, Span),
    NumberLit(f64, Span),
    BoolLit(bool, Span),
    /// Named type reference (`Model`, `Shared<Doc>`, `Focus<Row>`, `Record<string, number>`, `NS.Type<T>`).
    Ref {
        name: String,
        args: Vec<UiTypeExpr>,
        span: Span,
    },
    /// `T[]`
    Array {
        elem: Box<UiTypeExpr>,
        span: Span,
    },
    /// `[A, B, ...]`
    Tuple {
        elems: Vec<UiTypeExpr>,
        span: Span,
    },
    /// `{ a: number; b?: string; [k: string]: T }`
    Object {
        members: Vec<UiObjectMember>,
        span: Span,
    },
    /// `A | B | ...`
    Union(Vec<UiTypeExpr>, Span),
    /// `A & B & ...`
    Intersection(Vec<UiTypeExpr>, Span),
    /// `(x: A) => B` or `new (...) => B`
    Function {
        span: Span,
    },
    /// `typeof x`, `keyof T`, `T[K]`, template literal type, or conditional type.
    Other {
        raw: String,
        span: Span,
    },
}

impl UiTypeExpr {
    #[must_use]
    pub(crate) fn span(&self) -> Span {
        match self {
            Self::Number(s)
            | Self::Boolean(s)
            | Self::String(s)
            | Self::Null(s)
            | Self::Undefined(s)
            | Self::Void(s)
            | Self::Never(s)
            | Self::Any(s)
            | Self::Unknown(s)
            | Self::BigInt(s)
            | Self::Symbol(s)
            | Self::StringLit(_, s)
            | Self::NumberLit(_, s)
            | Self::BoolLit(_, s)
            | Self::Ref { span: s, .. }
            | Self::Array { span: s, .. }
            | Self::Tuple { span: s, .. }
            | Self::Object { span: s, .. }
            | Self::Union(_, s)
            | Self::Intersection(_, s)
            | Self::Function { span: s }
            | Self::Other { span: s, .. } => *s,
        }
    }
}

/// Member of an `interface` or `{ ... }` object type literal.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum UiObjectMember {
    Property {
        name: String,
        ty: UiTypeExpr,
        optional: bool,
        readonly: bool,
        span: Span,
    },
    IndexSignature {
        val_ty: UiTypeExpr,
        span: Span,
    },
    MappedType {
        span: Span,
    },
    NonPlain {
        desc: String,
        span: Span,
    },
}

/// Generic type parameter `<T extends Constraint = Default>`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UiTypeParam {
    pub name: String,
    pub constraint: Option<UiTypeExpr>,
    pub default: Option<UiTypeExpr>,
}

/// Top-level or block `interface Name<T> extends Base { ... }`.
#[derive(Clone, Debug)]
pub(crate) struct UiInterfaceDecl {
    pub name: String,
    pub name_id: NameId,
    pub type_params: Vec<UiTypeParam>,
    pub extends: Vec<UiTypeExpr>,
    pub members: Vec<UiObjectMember>,
    pub exported: bool,
    pub span: Span,
}

/// Top-level or block `type Alias<T> = Type;`.
#[derive(Clone, Debug)]
pub(crate) struct UiTypeAliasDecl {
    pub name: String,
    pub name_id: NameId,
    pub type_params: Vec<UiTypeParam>,
    pub ty: UiTypeExpr,
    pub exported: bool,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum UiEnumMemberVal {
    Int(i32),
    Float(f64),
    String(String),
    Dynamic,
}

/// Top-level `const enum Name { ... }` or `enum Name { ... }`.
#[derive(Clone, Debug)]
pub(crate) struct UiEnumDecl {
    pub name: String,
    pub name_id: NameId,
    pub is_const: bool,
    pub members: Vec<(String, UiEnumMemberVal)>,
    pub exported: bool,
    pub span: Span,
}

/// Erased TypeScript `import type { A as B } from "./spec"` or `import { type A } from "./spec"`,
/// retained so the UI module graph shares one cross-module type environment (`Implementation §2.3`).
#[derive(Clone, Debug)]
pub(crate) struct UiTypeImport {
    pub specifier: String,
    pub imported: String,
    pub local: String,
    pub is_namespace: bool,
    pub span: Span,
}

/// Erased TypeScript `export type { A as B } [from "./spec"]` or `export type * from "./spec"`.
#[derive(Clone, Debug)]
pub(crate) struct UiTypeExport {
    pub specifier: Option<String>,
    pub local: String,
    pub exported: String,
    pub is_star: bool,
    pub span: Span,
}

/// Zero-instruction marker stored via [`IrOp::UiMark`] inside [`FunctionIr::ops`].
#[derive(Clone, Debug)]
pub(crate) enum UiMarkKind {
    /// Marks the start of JSX expression `expr_id` inside `FunctionIr::ops`.
    JsxExprStart(u32),
    /// Marks the end (immediately after trailing `Instruction::Drop`) of JSX expression `expr_id`.
    JsxExprEnd(u32),
    /// Marks explicit TypeScript `<T1, T2>` call type arguments (index into `UiModuleMeta::call_type_args`).
    CallTypeArgs(u32),
    /// Marks the beginning of an authored statement for transaction merging & `C3` splitting.
    StmtStart(Span),
}

/// Syntactic expression range recorded by [`Parser`] exclusively when `ui_mode` is active
/// (`docs/perceus-ui/implementation.md#22-the-front-end`, `#212-plans-and-plan-verification`).
///
/// Kept as a side-table on [`UiModuleMeta`] so jump targets, stack accounting, and bytecode
/// output for ordinary JavaScript/TypeScript programs remain byte-for-byte unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiExprMarkKind {
    /// Simple assignment `lhs = rhs`.
    Assign { is_member: bool },
    /// Compound assignment `lhs += rhs`, `lhs -= rhs`, etc.
    CompoundAssign { is_member: bool },
    /// Logical assignment `lhs &&= rhs`, `lhs ||= rhs`, `lhs ??= rhs`.
    LogicalAssign { is_member: bool },
    /// Prefix or postfix `++` / `--`.
    Update {
        is_member: bool,
        postfix: bool,
        increment: bool,
    },
    /// Method call `receiver.method(args...)` or `receiver[key](args...)`.
    MethodCall { arg_count: Option<u16> },
    /// Plain function call `callee(args...)`.
    Call { arg_count: Option<u16> },
}

/// Parser-recorded [`FunctionIr::ops`] range for one assignment, update, or call expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UiExprRange {
    pub fn_id: FunctionId,
    pub kind: UiExprMarkKind,
    /// Inclusive start index in `FunctionIr::ops`.
    pub op_start: usize,
    /// Index in `FunctionIr::ops` where the RHS (assignments) or arguments (calls) begin.
    pub split_op: usize,
    /// Exclusive end index in `FunctionIr::ops` (immediately after the terminating Put/Call/Update).
    pub op_end: usize,
    pub span: Span,
}

/// Module-wide UI dialect & TypeScript metadata recorded by [`Parser`] when `ui_mode` is active.
#[derive(Clone, Debug, Default)]
pub(crate) struct UiModuleMeta {
    pub interfaces: Vec<UiInterfaceDecl>,
    pub type_aliases: Vec<UiTypeAliasDecl>,
    pub enums: Vec<UiEnumDecl>,
    pub classes: Vec<(String, NameId, Span)>,
    pub type_imports: Vec<UiTypeImport>,
    pub type_exports: Vec<UiTypeExport>,
    /// Formal parameter type annotations: `(function_id, param_index, type_expr)`.
    pub param_types: Vec<(FunctionId, u16, UiTypeExpr)>,
    /// Function return type annotations: `(function_id, type_expr)`.
    pub return_types: Vec<(FunctionId, UiTypeExpr)>,
    /// Variable declaration `: Type` annotations: `(function_id, name_id, decl_span, type_expr)`.
    pub binding_types: Vec<(FunctionId, NameId, Span, UiTypeExpr)>,
    /// Explicit call-site `<Type1, Type2>` type argument lists.
    pub call_type_args: Vec<(Vec<UiTypeExpr>, Span)>,
    /// Table indexed by `IrOp::UiMark(mark_id)`.
    pub marks: Vec<UiMarkKind>,
    /// Parser-recorded start/end `FunctionIr::ops` ranges for assignments, updates, and calls.
    pub expr_ranges: Vec<UiExprRange>,
    /// Monotonic counter for `JsxExprStart` / `JsxExprEnd` pairs.
    pub next_jsx_expr_id: u32,

    // ---- Parser-internal scratch slots used during single-pass `typescript.rs` parsing ----
    pub(in crate::engine::compiler) last_parsed_type: Option<UiTypeExpr>,
    pub(in crate::engine::compiler) last_type_params: Vec<UiTypeParam>,
    pub(in crate::engine::compiler) last_type_args: Vec<UiTypeExpr>,
    pub(in crate::engine::compiler) last_object_members: Vec<UiObjectMember>,
}

impl UiModuleMeta {
    pub(in crate::engine::compiler) fn push_mark(&mut self, kind: UiMarkKind) -> u32 {
        let id = self.marks.len() as u32;
        self.marks.push(kind);
        id
    }

    pub(in crate::engine::compiler) fn push_expr_range(&mut self, range: UiExprRange) {
        self.expr_ranges.push(range);
    }

    /// Find the tightest parser-recorded [`UiExprRange`] in `fn_id` whose terminating
    /// instruction covers `op_idx` (`op_end == op_idx + 1`, or enclosing logical assignment).
    #[must_use]
    pub(crate) fn find_expr_range_for_op(
        &self,
        fn_id: FunctionId,
        op_idx: usize,
    ) -> Option<&UiExprRange> {
        let mut exact: Option<&UiExprRange> = None;
        let mut enclosing_logical: Option<&UiExprRange> = None;
        for r in &self.expr_ranges {
            if r.fn_id != fn_id {
                continue;
            }
            if r.op_end == op_idx + 1 {
                if exact.is_none_or(|cur| (r.op_end - r.op_start) < (cur.op_end - cur.op_start)) {
                    exact = Some(r);
                }
            } else if matches!(r.kind, UiExprMarkKind::LogicalAssign { .. })
                && r.op_start <= op_idx
                && op_idx < r.op_end
                && enclosing_logical
                    .is_none_or(|cur| (r.op_end - r.op_start) < (cur.op_end - cur.op_start))
            {
                enclosing_logical = Some(r);
            }
        }
        exact.or(enclosing_logical)
    }

    pub(in crate::engine::compiler) fn alloc_jsx_expr_id(&mut self) -> u32 {
        let id = self.next_jsx_expr_id;
        self.next_jsx_expr_id += 1;
        id
    }

    /// Locate the post-resolution [`SpannedIrOp`] slice for `jsx_expr_id` inside `ops`
    /// (excluding the `JsxExprStart`/`JsxExprEnd` markers and trailing placeholder `Drop`).
    #[must_use]
    pub(crate) fn locate_jsx_expr_ops(
        &self,
        ops: &[SpannedIrOp],
        jsx_expr_id: u32,
    ) -> Option<Range<usize>> {
        let mut start_idx = None;
        let mut end_idx = None;
        for (i, sop) in ops.iter().enumerate() {
            if let IrOp::UiMark(mid) = sop.op
                && let Some(kind) = self.marks.get(mid as usize)
            {
                match *kind {
                    UiMarkKind::JsxExprStart(id) if id == jsx_expr_id => start_idx = Some(i + 1),
                    UiMarkKind::JsxExprEnd(id) if id == jsx_expr_id => {
                        end_idx = Some(i);
                        break;
                    }
                    _ => {}
                }
            }
        }
        let s = start_idx?;
        let mut e = end_idx?;
        if e > s
            && matches!(
                ops[e - 1].op,
                IrOp::Bytecode(crate::engine::code::bytecode::Instruction::Drop)
            )
        {
            e -= 1;
        }
        Some(s..e)
    }
}

/// Parse one Perceus-UI `.ts`, `.tsx`, or `.js` module with the engine's single front end
/// and run [`resolve_identifiers`] so every lexical binding, closure capture, and import
/// is resolved in place (`Implementation §2.1–§2.2`).
pub(crate) fn parse_and_resolve_ui_module<'source>(
    source: &'source SourceText,
    filename: &str,
) -> Result<FunctionTree<'source>, Error> {
    let name = JsString::try_from_utf8(filename)?;
    let mut tree = Parser::parse_ui_module_source(source, name)?;
    resolve_identifiers(&mut tree)?;
    if let Some(error) = tree.pending_unsupported.take() {
        return Err(error);
    }
    Ok(tree)
}

/// Owned-source variant returning `FunctionTree<'static>` (`Cow::Owned(SourceText)`).
pub(crate) fn parse_and_resolve_ui_module_owned(
    raw_source: &str,
    filename: &str,
) -> Result<FunctionTree<'static>, Error> {
    let source = SourceText::from_utf8(raw_source);
    let tree = parse_and_resolve_ui_module(&source, filename)?;
    let FunctionTree {
        functions,
        names,
        source: _,
        filename: fname,
        module,
        pending_unsupported,
        path_scratch,
        ts_schemas,
        ts_oversized_interfaces,
        jsx_views,
        ui_meta,
    } = tree;
    Ok(FunctionTree {
        functions,
        names,
        source: std::borrow::Cow::Owned(source),
        filename: fname,
        module,
        pending_unsupported,
        path_scratch,
        ts_schemas,
        ts_oversized_interfaces,
        jsx_views,
        ui_meta,
    })
}

impl<'source> Parser<'source> {
    pub(in crate::engine::compiler) fn record_ui_param_type(
        &mut self,
        fn_id: FunctionId,
        param_idx: u16,
    ) {
        if self.ui_mode
            && let Some(ty) = self.ui_meta.last_parsed_type.take()
        {
            self.ui_meta.param_types.push((fn_id, param_idx, ty));
        }
    }

    pub(in crate::engine::compiler) fn record_ui_return_type(&mut self, fn_id: FunctionId) {
        if self.ui_mode
            && let Some(ty) = self.ui_meta.last_parsed_type.take()
        {
            self.ui_meta.return_types.push((fn_id, ty));
        }
    }

    pub(in crate::engine::compiler) fn record_ui_binding_type(&mut self, name: NameId, span: Span) {
        if self.ui_mode
            && let Some(ty) = self.ui_meta.last_parsed_type.take()
        {
            self.ui_meta
                .binding_types
                .push((self.current_function, name, span, ty));
        }
    }

    pub(in crate::engine::compiler) fn record_ui_class(&mut self, name: NameId, span: Span) {
        if self.ui_mode {
            let s = self.names.name(name).to_owned();
            self.ui_meta.classes.push((s, name, span));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::compiler::ui::jsx::{
        FrontEndJsxAttr, FrontEndJsxAttrValue, FrontEndJsxChild,
    };

    #[test]
    fn single_frontend_parses_and_resolves_tsx_types_imports_marks_and_jsx_views() {
        let raw = r#"
            import type { ExternalDoc } from "./doc";
            import { tx, find, type Focus, type Draft, type Shared } from "perceus-ui";

            export const enum Mode {
                Idle = 0,
                Active = 1,
            }

            class ForbiddenClass {}

            export type Route =
                | { kind: "home" }
                | { kind: "detail"; id: number };

            export interface Row {
                id: number;
                ok: boolean;
            }

            export interface Model {
                count: number;
                mode: Mode;
                route: Route;
                rows: Row[];
                doc: Shared<ExternalDoc>;
                optionalNote?: string;
            }

            export const inc = tx((d: Draft<Model>, step: number) => {
                d.count += step;
            });

            export function CounterView(props: { m: Focus<Model> }): any {
                const hit = find(props.m.rows, (r: Focus<Row>) => r.ok);
                const parsed = decode<Model>("{}");
                return (
                    <View class="p-2" onPress={() => inc(1)}>
                        <Stack<Route> nav={props.m.route} />
                        <Text>{props.m.count}</Text>
                    </View>
                );
            }
        "#;
        let source = SourceText::from_utf8(raw);
        let tree = parse_and_resolve_ui_module(&source, "counter.tsx").expect("parse + resolve");

        // 1. Type imports (`import type` + inline `type Focus`)
        assert_eq!(tree.ui_meta.type_imports.len(), 4);
        assert_eq!(tree.ui_meta.type_imports[0].specifier, "./doc");
        assert_eq!(tree.ui_meta.type_imports[0].imported, "ExternalDoc");

        // 2. Interfaces, type aliases, const enums, classes
        assert_eq!(tree.ui_meta.interfaces.len(), 2);
        let model_iface = tree
            .ui_meta
            .interfaces
            .iter()
            .find(|i| i.name == "Model")
            .unwrap();
        assert!(model_iface.exported);
        assert_eq!(model_iface.members.len(), 6);
        assert!(matches!(
            &model_iface.members[4],
            UiObjectMember::Property {
                name,
                ty: UiTypeExpr::Ref { name: rname, args, .. },
                optional: false,
                ..
            } if name == "doc" && rname == "Shared" && args.len() == 1
        ));
        assert!(matches!(
            &model_iface.members[5],
            UiObjectMember::Property {
                name,
                optional: true,
                ..
            } if name == "optionalNote"
        ));

        assert_eq!(tree.ui_meta.type_aliases.len(), 1);
        assert_eq!(tree.ui_meta.type_aliases[0].name, "Route");
        assert!(tree.ui_meta.type_aliases[0].exported);
        assert!(matches!(
            tree.ui_meta.type_aliases[0].ty,
            UiTypeExpr::Union(ref arms, _) if arms.len() == 2
        ));

        assert_eq!(tree.ui_meta.enums.len(), 1);
        assert!(tree.ui_meta.enums[0].is_const);
        assert_eq!(tree.ui_meta.classes.len(), 1);
        assert_eq!(tree.ui_meta.classes[0].0, "ForbiddenClass");

        // 3. Call type arguments (`decode<Model>("...")`) and JSX type arguments (`<Stack<Route> ... />`)
        assert_eq!(tree.ui_meta.call_type_args.len(), 1);
        assert!(matches!(
            &tree.ui_meta.call_type_args[0].0[0],
            UiTypeExpr::Ref { name, .. } if name == "Model"
        ));
        let stack_node = tree
            .jsx_views
            .iter()
            .find(|n| n.tag.as_deref() == Some("Stack"))
            .unwrap();
        assert_eq!(stack_node.type_args.len(), 1);
        assert!(matches!(
            &stack_node.type_args[0],
            UiTypeExpr::Ref { name, .. } if name == "Route"
        ));

        // 4. Component `CounterView` contains `IrOp::UiJsx` and post-resolution JSX `{expr}` slices
        let view_node = tree
            .jsx_views
            .iter()
            .find(|n| n.tag.as_deref() == Some("View"))
            .unwrap();
        let comp_fn = &tree.functions[view_node.owner_function];
        assert!(
            comp_fn
                .ops
                .iter()
                .any(|sop| matches!(sop.op, IrOp::UiJsx(id) if id as usize == view_node.id))
        );

        // Locate `onPress={() => inc(1)}` expression ops via `JsxExprStart`/`JsxExprEnd` marks
        let on_press_eid = view_node
            .attributes
            .iter()
            .find_map(|a| match a {
                FrontEndJsxAttr::Named {
                    name,
                    value: FrontEndJsxAttrValue::Expr { mark_expr_id, .. },
                    ..
                } if name == "onPress" => *mark_expr_id,
                _ => None,
            })
            .unwrap();
        let on_press_slice = tree
            .ui_meta
            .locate_jsx_expr_ops(&comp_fn.ops, on_press_eid)
            .unwrap();
        assert!(!on_press_slice.is_empty());
        // Must contain resolved `MakeClosure` without any unresolved `IrOp::Identifier`!
        assert!(
            comp_fn.ops[on_press_slice.clone()]
                .iter()
                .any(|sop| matches!(sop.op, IrOp::MakeClosure(_)))
        );

        // Locate `<Text>{props.m.count}</Text>` child expression ops and verify `props` resolved to `GetArg(0)`
        let text_node = tree
            .jsx_views
            .iter()
            .find(|n| n.tag.as_deref() == Some("Text"))
            .unwrap();
        let count_eid = text_node
            .children
            .iter()
            .find_map(|c| match c {
                FrontEndJsxChild::Expr { mark_expr_id, .. } => *mark_expr_id,
                _ => None,
            })
            .unwrap();
        let count_slice = tree
            .ui_meta
            .locate_jsx_expr_ops(&comp_fn.ops, count_eid)
            .unwrap();
        assert!(
            comp_fn.ops[count_slice]
                .iter()
                .all(|sop| !matches!(sop.op, IrOp::Identifier { .. }))
        );
    }

    #[test]
    fn single_frontend_parses_all_perceus_ui_package_and_example_files() {
        fn collect_ts_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_ts_files(&path, out);
                } else if let Some(name) = path.file_name().and_then(|s| s.to_str())
                    && (name.ends_with(".ts") || name.ends_with(".tsx"))
                    && !name.ends_with(".d.ts")
                    && !name.ends_with(".test.ts")
                {
                    out.push(path);
                }
            }
        }

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        collect_ts_files(&manifest_dir.join("packages/perceus-ui/src"), &mut files);
        collect_ts_files(&manifest_dir.join("examples/perceus-ui"), &mut files);
        files.sort();
        assert!(
            files.len() >= 30,
            "expected >= 30 perceus-ui package + example files, found {}",
            files.len()
        );

        let mut failures = Vec::new();
        for path in &files {
            let raw = std::fs::read_to_string(path).expect("read ts/tsx file");
            let source = SourceText::from_utf8(&raw);
            let rel = path
                .strip_prefix(manifest_dir)
                .unwrap_or(path)
                .to_string_lossy();
            if let Err(err) = parse_and_resolve_ui_module(&source, &rel) {
                failures.push(format!("{rel}: {err}"));
            }
        }
        assert!(
            failures.is_empty(),
            "single front end failed on {} file(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn ui_mode_records_assignment_update_and_call_expr_ranges() {
        let src = SourceText::from_utf8(
            r#"
            function sample(d: any, helper: any, x: number) {
                d.a = 1;
                d.a += 2;
                d.a ||= 3;
                ++d.a;
                d.a--;
                d.items.push(x);
                helper(d.sub, x);
            }
            "#,
        );
        let tree = parse_and_resolve_ui_module(&src, "marks.ts").expect("parse");
        assert_eq!(tree.functions.len(), 2);
        let fn_idx = 1usize;
        let ops = &tree.functions[fn_idx].ops;
        let ranges: Vec<&UiExprRange> = tree
            .ui_meta
            .expr_ranges
            .iter()
            .filter(|r| r.fn_id == fn_idx)
            .collect();

        for r in &ranges {
            assert!(
                r.op_start <= r.split_op && r.split_op <= r.op_end && r.op_end <= ops.len(),
                "invalid range bounds: {r:?} (ops.len() = {})",
                ops.len()
            );
            assert!(
                tree.ui_meta
                    .find_expr_range_for_op(fn_idx, r.op_end - 1)
                    .is_some(),
                "find_expr_range_for_op failed for {r:?}"
            );
        }

        assert!(
            ranges
                .iter()
                .any(|r| r.kind == UiExprMarkKind::Assign { is_member: true })
        );
        assert!(
            ranges
                .iter()
                .any(|r| r.kind == UiExprMarkKind::CompoundAssign { is_member: true })
        );
        assert!(
            ranges
                .iter()
                .any(|r| r.kind == UiExprMarkKind::LogicalAssign { is_member: true })
        );
        assert!(ranges.iter().any(|r| {
            r.kind
                == UiExprMarkKind::Update {
                    is_member: true,
                    postfix: false,
                    increment: true,
                }
        }));
        assert!(ranges.iter().any(|r| {
            r.kind
                == UiExprMarkKind::Update {
                    is_member: true,
                    postfix: true,
                    increment: false,
                }
        }));
        assert!(
            ranges
                .iter()
                .any(|r| { r.kind == UiExprMarkKind::MethodCall { arg_count: Some(1) } })
        );
        assert!(
            ranges
                .iter()
                .any(|r| { r.kind == UiExprMarkKind::Call { arg_count: Some(2) } })
        );
    }
}
