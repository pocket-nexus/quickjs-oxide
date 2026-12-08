//! Per-function read/write summaries, call-graph purity analysis, and `PUI3xx` /
//! `PUI402` / `PUI403` static view checks
//! (`docs/perceus-ui/implementation.md#21-stages`, `#25-transactions`, `#26-views`).
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::ast::{
    UiArrayElem, UiArrowBody, UiBindingPattern, UiCallArg, UiExpr, UiForInit, UiJsxAttr,
    UiJsxAttrValue, UiJsxChild, UiJsxNode, UiObjProp, UiParam, UiStmt, UiType, UnaryOp,
};
use crate::engine::compiler::ui::diag::UiDiagnostic;
use crate::engine::compiler::ui::model::{DomainId, ModelLayout, ModelType, unwrap_focus_or_draft};
use crate::engine::compiler::ui::module_graph::{
    IntrinsicKind, LinkedProgram, ModuleId, ResolvedSymbol,
};

/// A static dependency path within a mask domain.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelPath {
    /// Whole domain root or struct/scalar field path (`["clock", "running"]`).
    Field(Vec<String>),
    /// Array length / order / membership (`["items"]`).
    ArrayStructure(Vec<String>),
    /// Some element(s) inside array (`["items"]`).
    ArrayElements(Vec<String>),
    /// Top-level numeric workspace buffer (`buffer_id`).
    Buffer(u16),
}

impl ModelPath {
    #[must_use]
    pub fn depth(&self) -> usize {
        match self {
            Self::Field(p) => p.len(),
            Self::ArrayStructure(p) | Self::ArrayElements(p) => p.len() + 1,
            Self::Buffer(_) => 1,
        }
    }

    #[must_use]
    pub fn parent(&self) -> Self {
        match self {
            Self::Field(p) => {
                if p.len() <= 1 {
                    Self::Field(Vec::new())
                } else {
                    Self::Field(p[..p.len() - 1].to_vec())
                }
            }
            Self::ArrayStructure(p) | Self::ArrayElements(p) => Self::Field(p.clone()),
            Self::Buffer(id) => Self::Buffer(*id),
        }
    }

    #[must_use]
    pub fn display_name(&self) -> String {
        match self {
            Self::Field(p) if p.is_empty() => "<root>".to_owned(),
            Self::Field(p) => p.join("."),
            Self::ArrayStructure(p) => format!("{}.$structure", p.join(".")),
            Self::ArrayElements(p) => format!("{}.$elements", p.join(".")),
            Self::Buffer(id) => format!("$buffer[{id}]"),
        }
    }
}

/// True when a write to `write_path` can affect a reader of `read_path` (`implementation.md` 3.1-3.2).
#[must_use]
pub fn paths_related(write_path: &ModelPath, read_path: &ModelPath) -> bool {
    match (write_path, read_path) {
        (ModelPath::Buffer(a), ModelPath::Buffer(b)) => a == b,
        (ModelPath::Buffer(_), _) | (_, ModelPath::Buffer(_)) => false,
        (ModelPath::Field(w), ModelPath::Field(r)) => is_prefix(w, r) || is_prefix(r, w),
        (ModelPath::Field(w), ModelPath::ArrayStructure(r) | ModelPath::ArrayElements(r)) => {
            is_prefix(w, r)
        }
        (ModelPath::ArrayStructure(w) | ModelPath::ArrayElements(w), ModelPath::Field(r)) => {
            // Writing array structure/elements affects readers of an ancestor struct slice `m` or `m.items`
            is_prefix(r, w)
        }
        (ModelPath::ArrayStructure(w), ModelPath::ArrayStructure(r)) => w == r,
        (ModelPath::ArrayElements(w), ModelPath::ArrayElements(r)) => w == r,
        // Note: `ArrayStructure(w)` vs `ArrayElements(r)` is intentionally DISJOINT when ONLY elements changed!
        // A structural mutation (`push`, `remove`, `d.items = ...`) records BOTH `ArrayStructure` and `ArrayElements` in `W(tx)`
        // when elements could also be read, while an element-only mutation (`d.items[i].f = v`) records ONLY `ArrayElements`!
        (ModelPath::ArrayStructure(_), ModelPath::ArrayElements(_))
        | (ModelPath::ArrayElements(_), ModelPath::ArrayStructure(_)) => false,
    }
}

fn is_prefix(short: &[String], long: &[String]) -> bool {
    short.len() <= long.len() && long[..short.len()] == *short
}

#[derive(Clone, Debug)]
pub struct HelperSummary {
    pub helper_id: usize,
    /// Relative paths read through each formal parameter `0..params.len()`.
    pub param_reads: Vec<BTreeSet<ModelPath>>,
    pub buffer_reads: BTreeSet<u16>,
    pub is_pure: bool,
    pub impure_site: Option<(ModuleId, Span, String)>,
}

#[derive(Clone, Debug)]
pub struct TxWriteSummary {
    pub tx_id: usize,
    pub domain_id: DomainId,
    pub slice_type: Option<ModelType>,
    pub unconditional_writes: BTreeSet<ModelPath>,
    pub conditional_writes: BTreeSet<ModelPath>,
    /// Writes inside child element domains when `tx` mutates `d.items[i].field = ...` (`(elem_domain, path)`).
    pub element_domain_writes: Vec<(DomainId, ModelPath)>,
    /// Reads performed by the `tx` body (`R(tx)`).
    pub reads: BTreeSet<ModelPath>,
}

impl TxWriteSummary {
    #[must_use]
    pub fn all_writes(&self) -> BTreeSet<ModelPath> {
        let mut all = self.unconditional_writes.clone();
        all.extend(self.conditional_writes.iter().cloned());
        all
    }
}

/// Identified reader site for read-equivalence-class dirty-bit allocation.
#[derive(Clone, Debug)]
pub struct ReaderSite {
    pub id: usize,
    pub domain_id: DomainId,
    pub owner_component: Option<usize>,
    pub label: String,
    pub paths: BTreeSet<ModelPath>,
}

#[derive(Clone, Debug)]
pub struct ComponentSummary {
    pub comp_id: usize,
    pub reader_ids: Vec<usize>,
    pub child_components: BTreeSet<usize>,
    pub local_fields: Vec<(String, LocalFieldKind)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalFieldKind {
    Number,
    Boolean,
    String,
}

/// Complete program summaries across helpers, transactions, components, and subscriptions.
#[derive(Clone, Debug)]
pub struct ProgramSummaries {
    pub helpers: Vec<HelperSummary>,
    pub txs: Vec<TxWriteSummary>,
    pub components: Vec<ComponentSummary>,
    pub readers: Vec<ReaderSite>,
    pub subscription_reader_id: Option<usize>,
}

/// Compute per-function summaries (`R`, `W`, call-graph purity) and check `PUI3xx`, `PUI402`, `PUI403`.
pub fn compute_summaries(prog: &mut LinkedProgram, layout: &ModelLayout) -> ProgramSummaries {
    // 1. Compute helper summaries + call-graph purity to fixpoint
    let helpers = compute_helper_summaries(prog, layout);

    // 2. Compute transaction write/read summaries (propagating synchronous sub-tx composition)
    let txs = compute_tx_summaries(prog, layout, &helpers);

    // 3. Analyze components & subscriptions, checking `PUI301`, `PUI310`, `PUI311`, `PUI312`, `PUI320`, `PUI402`, `PUI403`
    let mut readers = Vec::new();
    let mut components = Vec::with_capacity(prog.components.len());
    for cid in 0..prog.components.len() {
        if prog.reachable_components.contains(&cid) {
            let cs = analyze_component_view(prog, layout, &helpers, cid, &mut readers);
            components.push(cs);
        } else {
            components.push(ComponentSummary {
                comp_id: cid,
                reader_ids: Vec::new(),
                child_components: BTreeSet::new(),
                local_fields: Vec::new(),
            });
        }
    }

    let mut subscription_reader_id = None;
    if let Some(app) = prog.app.clone()
        && let Some(ResolvedSymbol::Helper(sub_hid)) = app.subscriptions_sym
    {
        subscription_reader_id = Some(analyze_subscriptions_fn(
            prog,
            layout,
            &helpers,
            sub_hid,
            &mut readers,
        ));
    }

    ProgramSummaries {
        helpers,
        txs,
        components,
        readers,
        subscription_reader_id,
    }
}

fn compute_helper_summaries(prog: &LinkedProgram, _layout: &ModelLayout) -> Vec<HelperSummary> {
    let mut summaries: Vec<HelperSummary> = prog
        .helpers
        .iter()
        .map(|h| HelperSummary {
            helper_id: h.helper_id,
            param_reads: vec![BTreeSet::new(); h.params.len()],
            buffer_reads: BTreeSet::new(),
            is_pure: !h.is_async && !h.is_generator,
            impure_site: if h.is_async || h.is_generator {
                Some((
                    h.module_id,
                    h.span,
                    "async/generator functions are not pure view helpers".to_owned(),
                ))
            } else {
                None
            },
        })
        .collect();

    // Direct scan per helper
    let mut callee_edges: Vec<Vec<(usize, Vec<Option<usize>>)>> =
        vec![Vec::new(); prog.helpers.len()];
    for h in &prog.helpers {
        let mut param_map: BTreeMap<String, (usize, Vec<String>)> = BTreeMap::new();
        for (i, p) in h.params.iter().enumerate() {
            if let Some(name) = p.ident_name() {
                param_map.insert(name.to_owned(), (i, Vec::new()));
            }
        }
        let mut scanner = HelperScanner {
            prog,
            mod_id: h.module_id,
            param_map,
            param_reads: vec![BTreeSet::new(); h.params.len()],
            buffer_reads: BTreeSet::new(),
            impure_site: summaries[h.helper_id].impure_site.clone(),
            helper_calls: Vec::new(),
        };
        scanner.scan_stmts(&h.body);
        summaries[h.helper_id].param_reads = scanner.param_reads;
        summaries[h.helper_id].buffer_reads = scanner.buffer_reads;
        if let Some(imp) = scanner.impure_site {
            summaries[h.helper_id].is_pure = false;
            summaries[h.helper_id].impure_site = Some(imp);
        }
        callee_edges[h.helper_id] = scanner.helper_calls;
    }

    // Propagate purity and parameter read sets across helper call graph
    for _ in 0..prog.helpers.len() + 1 {
        let mut changed = false;
        for hid in 0..prog.helpers.len() {
            for (callee_id, arg_param_origins) in &callee_edges[hid] {
                if !summaries[*callee_id].is_pure && summaries[hid].is_pure {
                    summaries[hid].is_pure = false;
                    summaries[hid].impure_site = summaries[*callee_id].impure_site.clone();
                    changed = true;
                }
                let callee_bufs = summaries[*callee_id].buffer_reads.clone();
                for b in callee_bufs {
                    if summaries[hid].buffer_reads.insert(b) {
                        changed = true;
                    }
                }
                for (arg_idx, caller_p) in arg_param_origins.iter().enumerate() {
                    if let Some(cp_idx) = caller_p
                        && let Some(c_reads) =
                            summaries[*callee_id].param_reads.get(arg_idx).cloned()
                    {
                        for p in c_reads {
                            if summaries[hid].param_reads[*cp_idx].insert(p) {
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    summaries
}

struct HelperScanner<'a> {
    prog: &'a LinkedProgram,
    mod_id: ModuleId,
    /// `local_var -> (param_idx, field_prefix)`
    param_map: BTreeMap<String, (usize, Vec<String>)>,
    param_reads: Vec<BTreeSet<ModelPath>>,
    buffer_reads: BTreeSet<u16>,
    impure_site: Option<(ModuleId, Span, String)>,
    helper_calls: Vec<(usize, Vec<Option<usize>>)>,
}

impl<'a> HelperScanner<'a> {
    fn mark_impure(&mut self, span: Span, reason: impl Into<String>) {
        if self.impure_site.is_none() {
            self.impure_site = Some((self.mod_id, span, reason.into()));
        }
    }

    fn extract_param_chain(&self, expr: &UiExpr) -> Option<(usize, Vec<String>)> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => self.param_map.get(n).cloned(),
            UiExpr::Member { object, prop, .. } => {
                let (pidx, mut chain) = self.extract_param_chain(object)?;
                if prop != "length" {
                    chain.push(prop.clone());
                }
                Some((pidx, chain))
            }
            UiExpr::Index { object, .. } => self.extract_param_chain(object),
            _ => None,
        }
    }

    fn scan_stmts(&mut self, stmts: &[UiStmt]) {
        for s in stmts {
            match s {
                UiStmt::Block(b, _) => self.scan_stmts(b),
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let Some(init) = &d.init {
                            self.scan_expr(init);
                            if let UiBindingPattern::Ident(vname, _) = &d.pattern
                                && let Some(chain) = self.extract_param_chain(init)
                            {
                                self.param_map.insert(vname.clone(), chain);
                            }
                        }
                    }
                }
                UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) | UiStmt::Throw(e, _) => {
                    self.scan_expr(e);
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.scan_expr(cond);
                    self.scan_stmts(std::slice::from_ref(then_branch));
                    if let Some(el) = else_branch {
                        self.scan_stmts(std::slice::from_ref(el));
                    }
                }
                UiStmt::Switch { disc, cases, .. } => {
                    self.scan_expr(disc);
                    for c in cases {
                        if let Some(t) = &c.test {
                            self.scan_expr(t);
                        }
                        self.scan_stmts(&c.stmts);
                    }
                }
                UiStmt::For {
                    init,
                    cond,
                    update,
                    body,
                    ..
                } => {
                    if let Some(fi) = init {
                        match &**fi {
                            UiForInit::Var { decls, .. } => {
                                for d in decls {
                                    if let Some(e) = &d.init {
                                        self.scan_expr(e);
                                    }
                                }
                            }
                            UiForInit::Expr(e) => self.scan_expr(e),
                        }
                    }
                    if let Some(c) = cond {
                        self.scan_expr(c);
                    }
                    if let Some(u) = update {
                        self.scan_expr(u);
                    }
                    self.scan_stmts(std::slice::from_ref(body));
                }
                UiStmt::ForOf { iterable, body, .. } => {
                    self.scan_expr(iterable);
                    self.scan_stmts(std::slice::from_ref(body));
                }
                UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
                    self.scan_expr(cond);
                    self.scan_stmts(std::slice::from_ref(body));
                }
                _ => {}
            }
        }
    }

    fn scan_expr(&mut self, expr: &UiExpr) {
        match expr {
            UiExpr::Ident(name, _) => {
                if let Some((pidx, chain)) = self.param_map.get(name) {
                    self.param_reads[*pidx].insert(ModelPath::Field(chain.clone()));
                } else if let Some(ResolvedSymbol::Buffer(bid)) =
                    self.prog.resolve_value(self.mod_id, name)
                {
                    self.buffer_reads.insert(self.prog.buffers[bid].buffer_id);
                }
            }
            UiExpr::Member {
                object, prop, span, ..
            } => {
                if let Some((pidx, mut chain)) = self.extract_param_chain(object) {
                    if prop == "length" {
                        self.param_reads[pidx].insert(ModelPath::ArrayStructure(chain));
                    } else {
                        chain.push(prop.clone());
                        self.param_reads[pidx].insert(ModelPath::Field(chain));
                    }
                } else {
                    self.scan_expr(object);
                }
                let _ = span;
            }
            UiExpr::Index { object, index, .. } => {
                if let Some((pidx, chain)) = self.extract_param_chain(object) {
                    self.param_reads[pidx].insert(ModelPath::ArrayElements(chain.clone()));
                    self.param_reads[pidx].insert(ModelPath::Field(chain));
                } else {
                    self.scan_expr(object);
                }
                self.scan_expr(index);
            }
            UiExpr::Assign {
                target,
                value,
                span,
                ..
            } => {
                // Check if mutating a parameter property or top-level buffer!
                if matches!(
                    target.peel_parens(),
                    UiExpr::Member { .. } | UiExpr::Index { .. }
                ) {
                    if self.extract_param_chain(target).is_some() {
                        self.mark_impure(*span, "mutates a parameter object");
                    }
                    if let UiExpr::Index { object, .. } = target.peel_parens()
                        && let Some(ResolvedSymbol::Buffer(_)) =
                            self.prog.resolve_member_symbol(self.mod_id, object)
                    {
                        self.mark_impure(*span, "mutates a numeric workspace buffer");
                    }
                }
                self.scan_expr(target);
                self.scan_expr(value);
            }
            UiExpr::Update {
                expr: inner, span, ..
            } => {
                if matches!(
                    inner.peel_parens(),
                    UiExpr::Member { .. } | UiExpr::Index { .. }
                ) && self.extract_param_chain(inner).is_some()
                {
                    self.mark_impure(*span, "mutates a parameter object");
                }
                self.scan_expr(inner);
            }
            UiExpr::Call {
                callee, args, span, ..
            } => {
                if let Some(imp_reason) = is_impure_global_call(self.prog, self.mod_id, callee) {
                    self.mark_impure(*span, imp_reason);
                }
                if let Some(sym) = self.prog.resolve_member_symbol(self.mod_id, callee) {
                    match sym {
                        ResolvedSymbol::Tx(_) => {
                            self.mark_impure(*span, "dispatches a transaction");
                        }
                        ResolvedSymbol::Port(_) | ResolvedSymbol::HostBinding(..) => {
                            self.mark_impure(*span, "invokes a host port directly");
                        }
                        ResolvedSymbol::Helper(hid) => {
                            let origins: Vec<Option<usize>> = args
                                .iter()
                                .map(|a| match a {
                                    UiCallArg::Expr(e) => {
                                        self.extract_param_chain(e).map(|(idx, _)| idx)
                                    }
                                    UiCallArg::Spread(..) => None,
                                })
                                .collect();
                            self.helper_calls.push((hid, origins));
                        }
                        _ => {}
                    }
                }
                self.scan_expr(callee);
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.scan_expr(e);
                    }
                }
            }
            UiExpr::New {
                callee, args, span, ..
            } => {
                if let UiExpr::Ident(cname, _) = callee.peel_parens()
                    && cname == "Date"
                {
                    self.mark_impure(*span, "`new Date()` reads wall-clock time");
                }
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.scan_expr(e);
                    }
                }
            }
            UiExpr::Paren(e, _)
            | UiExpr::NonNull(e, _)
            | UiExpr::TypeAs { expr: e, .. }
            | UiExpr::Unary { expr: e, .. } => self.scan_expr(e),
            UiExpr::Binary { left, right, .. } => {
                self.scan_expr(left);
                self.scan_expr(right);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.scan_expr(cond);
                self.scan_expr(then_expr);
                self.scan_expr(else_expr);
            }
            UiExpr::Array(elems, _) => {
                for el in elems {
                    if let UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) = el {
                        self.scan_expr(e);
                    }
                }
            }
            UiExpr::Object(props, _) => {
                for p in props {
                    if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } =
                        p
                    {
                        self.scan_expr(value);
                    }
                }
            }
            UiExpr::Template { parts, .. } => {
                for (e, _) in parts {
                    self.scan_expr(e);
                }
            }
            UiExpr::Arrow { body, .. } => match body {
                UiArrowBody::Expr(e) => self.scan_expr(e),
                UiArrowBody::Block(b) => self.scan_stmts(b),
            },
            _ => {}
        }
    }
}

pub fn is_impure_global_call(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    callee: &UiExpr,
) -> Option<&'static str> {
    match callee.peel_parens() {
        UiExpr::Member { object, prop, .. } => {
            if let UiExpr::Ident(obj_name, _) = object.peel_parens() {
                if prog.resolve_value(mod_id, obj_name).is_none() {
                    if obj_name == "Date" && prop == "now" {
                        return Some("`Date.now()` reads nondeterministic wall-clock time");
                    }
                    if obj_name == "performance" && prop == "now" {
                        return Some("`performance.now()` reads nondeterministic host time");
                    }
                    if obj_name == "Math" && prop == "random" {
                        return Some("`Math.random()` is nondeterministic");
                    }
                    if obj_name == "ui" {
                        return Some("direct `ui.*` host call");
                    }
                    if obj_name == "console" {
                        return Some("`console.*` side effect");
                    }
                }
                if let Some(ResolvedSymbol::Port(_)) = prog.resolve_value(mod_id, obj_name) {
                    // Note: `Port.op(...)` merely constructs command data when passed to `fx.send`,
                    // handled explicitly in `tx.rs`; in a view it is impure (`PUI301`).
                    return Some("port command inside a pure view/helper");
                }
            }
            None
        }
        UiExpr::Ident(fname, _) => {
            if prog.resolve_value(mod_id, fname).is_none()
                && matches!(
                    fname.as_str(),
                    "fetch"
                        | "setTimeout"
                        | "setInterval"
                        | "requestAnimationFrame"
                        | "queueMicrotask"
                )
            {
                return Some("direct host async/timer effect");
            }
            None
        }
        _ => None,
    }
}

// ---- Transaction Write & Read Summaries ----

fn compute_tx_summaries(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    _helpers: &[HelperSummary],
) -> Vec<TxWriteSummary> {
    let mut out = Vec::with_capacity(prog.txs.len());
    let mut sub_tx_calls: Vec<Vec<(usize, Vec<String>, bool)>> = vec![Vec::new(); prog.txs.len()];

    for tx in &prog.txs {
        let draft_name = tx.draft_param.ident_name().unwrap_or("d").to_owned();
        let slice_type = resolve_tx_slice_type(prog, layout, tx.module_id, &tx.draft_param);
        let domain_id = slice_type
            .as_ref()
            .and_then(|st| layout.elem_type_to_domain.get(st).copied())
            .unwrap_or(0);

        let mut collector = TxSummaryCollector {
            prog,
            layout,
            mod_id: tx.module_id,
            draft_cursors: BTreeMap::from([(draft_name, (Vec::new(), false))]),
            slice_type: slice_type.clone(),
            unconditional_writes: BTreeSet::new(),
            conditional_writes: BTreeSet::new(),
            element_domain_writes: Vec::new(),
            reads: BTreeSet::new(),
            sub_calls: Vec::new(),
            in_branch: false,
        };
        collector.scan_stmts(&tx.body);
        sub_tx_calls[tx.tx_id as usize] = collector.sub_calls;
        out.push(TxWriteSummary {
            tx_id: tx.tx_id as usize,
            domain_id,
            slice_type,
            unconditional_writes: collector.unconditional_writes,
            conditional_writes: collector.conditional_writes,
            element_domain_writes: collector.element_domain_writes,
            reads: collector.reads,
        });
    }

    // Propagate synchronous sub-transaction writes `subTx(d.slice, ...)`!
    for _ in 0..prog.txs.len() + 1 {
        let mut changed = false;
        for tid in 0..prog.txs.len() {
            for (sub_id, prefix, is_elem) in sub_tx_calls[tid].clone() {
                if is_elem {
                    let p = ModelPath::ArrayElements(prefix);
                    if out[tid].conditional_writes.insert(p) {
                        changed = true;
                    }
                    let sub_dom = out[sub_id].domain_id;
                    for wp in out[sub_id].all_writes() {
                        let pair = (sub_dom, wp);
                        if !out[tid].element_domain_writes.contains(&pair) {
                            out[tid].element_domain_writes.push(pair);
                            changed = true;
                        }
                    }
                } else {
                    for wp in out[sub_id].all_writes() {
                        let prefixed = prefix_model_path(&prefix, &wp);
                        if out[tid].conditional_writes.insert(prefixed) {
                            changed = true;
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    out
}

pub fn resolve_tx_slice_type(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    draft_param: &UiParam,
) -> Option<ModelType> {
    let uty = draft_param.ty.as_ref().and_then(unwrap_focus_or_draft)?;
    match uty {
        UiType::Ref { name, .. } => {
            if let Some(crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                iid,
            )) = prog.resolve_type(mod_id, name)
            {
                let iname = &prog.interfaces[iid].local_name;
                return layout
                    .structs
                    .iter()
                    .find(|s| s.original_name == *iname)
                    .map(|s| ModelType::Struct(s.id));
            }
            layout.root_type.clone()
        }
        UiType::Array(elem, _) => {
            if let UiType::Ref { name, .. } = elem.as_ref()
                && let Some(crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                    iid,
                )) = prog.resolve_type(mod_id, name)
            {
                let iname = &prog.interfaces[iid].local_name;
                if let Some(st) = layout.structs.iter().find(|s| s.original_name == *iname) {
                    return Some(ModelType::Array(Box::new(ModelType::Struct(st.id))));
                }
            }
            None
        }
        _ => layout.root_type.clone(),
    }
}

fn prefix_model_path(prefix: &[String], path: &ModelPath) -> ModelPath {
    if prefix.is_empty() {
        return path.clone();
    }
    match path {
        ModelPath::Field(f) => {
            let mut v = prefix.to_vec();
            v.extend(f.iter().cloned());
            ModelPath::Field(v)
        }
        ModelPath::ArrayStructure(f) => {
            let mut v = prefix.to_vec();
            v.extend(f.iter().cloned());
            ModelPath::ArrayStructure(v)
        }
        ModelPath::ArrayElements(f) => {
            let mut v = prefix.to_vec();
            v.extend(f.iter().cloned());
            ModelPath::ArrayElements(v)
        }
        ModelPath::Buffer(b) => ModelPath::Buffer(*b),
    }
}

struct TxSummaryCollector<'a> {
    prog: &'a LinkedProgram,
    layout: &'a ModelLayout,
    mod_id: ModuleId,
    /// `cursor_var -> (array_or_struct_prefix, has_index_hop)`
    /// If `has_index_hop == true`, `prefix` is the array field chain (e.g. `["items"]`).
    draft_cursors: BTreeMap<String, (Vec<String>, bool)>,
    slice_type: Option<ModelType>,
    unconditional_writes: BTreeSet<ModelPath>,
    conditional_writes: BTreeSet<ModelPath>,
    element_domain_writes: Vec<(DomainId, ModelPath)>,
    reads: BTreeSet<ModelPath>,
    sub_calls: Vec<(usize, Vec<String>, bool)>,
    in_branch: bool,
}

impl<'a> TxSummaryCollector<'a> {
    fn record_write(&mut self, path: ModelPath) {
        if self.in_branch {
            self.conditional_writes.insert(path);
        } else {
            self.unconditional_writes.insert(path);
        }
    }

    /// Resolve a draft expression to `(root_prefix, elem_sub_fields_if_indexed)`:
    /// - `d.a.b` -> `Some((["a", "b"], None))`
    /// - `d.items[i]` -> `Some((["items"], Some([])))`
    /// - `d.items[i].done` -> `Some((["items"], Some(["done"])))`
    fn resolve_draft_target(&self, expr: &UiExpr) -> Option<(Vec<String>, Option<Vec<String>>)> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => {
                let (p, indexed) = self.draft_cursors.get(n)?;
                if *indexed {
                    Some((p.clone(), Some(Vec::new())))
                } else {
                    Some((p.clone(), None))
                }
            }
            UiExpr::Member { object, prop, .. } => {
                let (mut base, elem_sub) = self.resolve_draft_target(object)?;
                if let Some(mut sub) = elem_sub {
                    sub.push(prop.clone());
                    Some((base, Some(sub)))
                } else {
                    base.push(prop.clone());
                    Some((base, None))
                }
            }
            UiExpr::Index { object, .. } => {
                let (base, _) = self.resolve_draft_target(object)?;
                Some((base, Some(Vec::new())))
            }
            _ => None,
        }
    }

    fn record_elem_domain_write(&mut self, arr_chain: &[String], elem_fields: Vec<String>) {
        if let Some(root_ty) = &self.slice_type
            && let Some(ModelType::Array(elem_ty)) =
                self.layout.resolve_field_chain(root_ty, arr_chain)
            && let Some(&edom) = self.layout.elem_type_to_domain.get(elem_ty.as_ref())
        {
            let p = ModelPath::Field(elem_fields);
            if !self.element_domain_writes.contains(&(edom, p.clone())) {
                self.element_domain_writes.push((edom, p));
            }
        }
    }

    fn scan_stmts(&mut self, stmts: &[UiStmt]) {
        for s in stmts {
            match s {
                UiStmt::Block(b, _) => self.scan_stmts(b),
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let Some(init) = &d.init {
                            self.scan_expr(init);
                            if let UiBindingPattern::Ident(vname, _) = &d.pattern
                                && let Some((prefix, elem_sub)) = self.resolve_draft_target(init)
                            {
                                self.draft_cursors
                                    .insert(vname.clone(), (prefix, elem_sub.is_some()));
                            }
                        }
                    }
                }
                UiStmt::Return(e, _) => {
                    if let Some(ex) = e {
                        self.scan_expr(ex);
                    }
                    // Anything after an early return is conditional!
                    self.in_branch = true;
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.scan_expr(cond);
                    let prev = self.in_branch;
                    self.in_branch = true;
                    self.scan_stmts(std::slice::from_ref(then_branch));
                    if let Some(el) = else_branch {
                        self.scan_stmts(std::slice::from_ref(el));
                    }
                    // If `then` or `else` contained a `Return`, subsequent statements remain conditional!
                    if !stmt_has_return(then_branch)
                        && !else_branch.as_deref().is_some_and(stmt_has_return)
                    {
                        self.in_branch = prev;
                    }
                }
                UiStmt::Switch { disc, cases, .. } => {
                    self.scan_expr(disc);
                    let prev = self.in_branch;
                    self.in_branch = true;
                    let mut any_ret = false;
                    for c in cases {
                        if let Some(t) = &c.test {
                            self.scan_expr(t);
                        }
                        self.scan_stmts(&c.stmts);
                        if c.stmts.iter().any(stmt_has_return) {
                            any_ret = true;
                        }
                    }
                    if !any_ret {
                        self.in_branch = prev;
                    }
                }
                UiStmt::For {
                    init,
                    cond,
                    update,
                    body,
                    ..
                } => {
                    if let Some(fi) = init {
                        match &**fi {
                            UiForInit::Var { decls, .. } => {
                                for d in decls {
                                    if let Some(e) = &d.init {
                                        self.scan_expr(e);
                                    }
                                }
                            }
                            UiForInit::Expr(e) => self.scan_expr(e),
                        }
                    }
                    if let Some(c) = cond {
                        self.scan_expr(c);
                    }
                    if let Some(u) = update {
                        self.scan_expr(u);
                    }
                    let prev = self.in_branch;
                    self.in_branch = true;
                    self.scan_stmts(std::slice::from_ref(body));
                    self.in_branch = prev;
                }
                UiStmt::ForOf {
                    binding,
                    iterable,
                    body,
                    ..
                } => {
                    self.scan_expr(iterable);
                    if let UiBindingPattern::Ident(bname, _) = binding
                        && let Some((prefix, _)) = self.resolve_draft_target(iterable)
                    {
                        self.draft_cursors.insert(bname.clone(), (prefix, true));
                    }
                    let prev = self.in_branch;
                    self.in_branch = true;
                    self.scan_stmts(std::slice::from_ref(body));
                    self.in_branch = prev;
                }
                UiStmt::While { cond, body, .. } | UiStmt::DoWhile { body, cond, .. } => {
                    self.scan_expr(cond);
                    let prev = self.in_branch;
                    self.in_branch = true;
                    self.scan_stmts(std::slice::from_ref(body));
                    self.in_branch = prev;
                }
                UiStmt::Expr(e, _) | UiStmt::Throw(e, _) => self.scan_expr(e),
                _ => {}
            }
        }
    }

    fn scan_expr(&mut self, expr: &UiExpr) {
        match expr {
            UiExpr::Assign { target, value, .. } => {
                if let Some((prefix, elem_sub)) = self.resolve_draft_target(target) {
                    if let Some(sub) = elem_sub {
                        self.record_write(ModelPath::ArrayElements(prefix.clone()));
                        self.record_elem_domain_write(&prefix, sub);
                    } else {
                        // If replacing an entire array field `d.items = [...]`, mark both structure and elements!
                        let is_arr = self
                            .slice_type
                            .as_ref()
                            .and_then(|st| self.layout.resolve_field_chain(st, &prefix))
                            .is_some_and(|t| matches!(t, ModelType::Array(_)));
                        if is_arr {
                            self.record_write(ModelPath::ArrayStructure(prefix.clone()));
                            self.record_write(ModelPath::ArrayElements(prefix.clone()));
                        }
                        self.record_write(ModelPath::Field(prefix));
                    }
                } else if let UiExpr::Index { object, index, .. } = target.peel_parens() {
                    if let Some(ResolvedSymbol::Buffer(bid)) =
                        self.prog.resolve_member_symbol(self.mod_id, object)
                    {
                        let buf_id = self.prog.buffers[bid].buffer_id;
                        self.record_write(ModelPath::Buffer(buf_id));
                    }
                    self.scan_expr(index);
                }
                self.scan_expr(value);
            }
            UiExpr::Update { expr: inner, .. } => {
                if let Some((prefix, elem_sub)) = self.resolve_draft_target(inner) {
                    if let Some(sub) = elem_sub {
                        self.record_write(ModelPath::ArrayElements(prefix.clone()));
                        self.record_elem_domain_write(&prefix, sub);
                    } else {
                        self.record_write(ModelPath::Field(prefix));
                    }
                }
                self.scan_expr(inner);
            }
            UiExpr::Call { callee, args, .. } => {
                // 1. Linear array mutation methods `d.items.push(...)`, `removeWhere(...)`, etc.
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && let Some((arr_prefix, None)) = self.resolve_draft_target(object)
                    && matches!(
                        prop.as_str(),
                        "push"
                            | "pop"
                            | "insert"
                            | "removeAt"
                            | "removeWhere"
                            | "swap"
                            | "move"
                            | "clear"
                            | "truncate"
                            | "sortBy"
                            | "shift"
                            | "unshift"
                            | "splice"
                            | "reverse"
                    )
                {
                    self.record_write(ModelPath::ArrayStructure(arr_prefix.clone()));
                    self.record_write(ModelPath::ArrayElements(arr_prefix));
                }
                // 2. Synchronous sub-transaction composition `subTx(d.slice, ...)`
                if let Some(ResolvedSymbol::Tx(sub_tid)) =
                    self.prog.resolve_member_symbol(self.mod_id, callee)
                    && let Some(UiCallArg::Expr(first_arg)) = args.first()
                    && let Some((prefix, elem_sub)) = self.resolve_draft_target(first_arg)
                {
                    self.sub_calls.push((sub_tid, prefix, elem_sub.is_some()));
                }
                // 3. `nextRandom(d)` mutates `d.seed` (or root)
                if let Some(ResolvedSymbol::Intrinsic(IntrinsicKind::NextRandom)) =
                    self.prog.resolve_member_symbol(self.mod_id, callee)
                    && let Some(UiCallArg::Expr(first_arg)) = args.first()
                    && let Some((mut prefix, None)) = self.resolve_draft_target(first_arg)
                {
                    prefix.push("seed".to_owned());
                    self.record_write(ModelPath::Field(prefix));
                }
                // 4. `perceus-ui/nav` draft helpers `push(d.nav, r)`, `pop(d.nav)`, `replace(d.nav, r)`, `resetTo(d.nav, r)`
                if let Some(ResolvedSymbol::Helper(hid)) =
                    self.prog.resolve_member_symbol(self.mod_id, callee)
                    && self.prog.modules[self.prog.helpers[hid].module_id]
                        .logical_path
                        .ends_with("perceus-ui/nav.tsx")
                    && matches!(
                        self.prog.helpers[hid].local_name.as_str(),
                        "push" | "pop" | "replace" | "resetTo"
                    )
                    && let Some(UiCallArg::Expr(first_arg)) = args.first()
                    && let Some((prefix, None)) = self.resolve_draft_target(first_arg)
                {
                    let mut stack_p = prefix.clone();
                    stack_p.push("stack".to_owned());
                    let mut idx_p = prefix;
                    idx_p.push("index".to_owned());
                    self.record_write(ModelPath::ArrayStructure(stack_p.clone()));
                    self.record_write(ModelPath::ArrayElements(stack_p));
                    self.record_write(ModelPath::Field(idx_p));
                }
                self.scan_expr(callee);
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.scan_expr(e);
                    }
                }
            }
            UiExpr::Member { object, prop, .. } => {
                if let Some((mut prefix, elem_sub)) = self.resolve_draft_target(object) {
                    if elem_sub.is_none() {
                        if prop == "length" {
                            self.reads.insert(ModelPath::ArrayStructure(prefix));
                        } else {
                            prefix.push(prop.clone());
                            self.reads.insert(ModelPath::Field(prefix));
                        }
                    }
                } else {
                    self.scan_expr(object);
                }
            }
            UiExpr::Index { object, index, .. } => {
                self.scan_expr(object);
                self.scan_expr(index);
            }
            UiExpr::Paren(e, _)
            | UiExpr::NonNull(e, _)
            | UiExpr::TypeAs { expr: e, .. }
            | UiExpr::Unary { expr: e, .. } => self.scan_expr(e),
            UiExpr::Binary { left, right, .. } => {
                self.scan_expr(left);
                self.scan_expr(right);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.scan_expr(cond);
                self.scan_expr(then_expr);
                self.scan_expr(else_expr);
            }
            UiExpr::Object(props, _) => {
                for p in props {
                    if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } =
                        p
                    {
                        self.scan_expr(value);
                    }
                }
            }
            UiExpr::Array(elems, _) => {
                for el in elems {
                    if let UiArrayElem::Expr(e) | UiArrayElem::Spread(e, _) = el {
                        self.scan_expr(e);
                    }
                }
            }
            UiExpr::Template { parts, .. } => {
                for (e, _) in parts {
                    self.scan_expr(e);
                }
            }
            _ => {}
        }
    }
}

fn stmt_has_return(stmt: &UiStmt) -> bool {
    match stmt {
        UiStmt::Return(..) => true,
        UiStmt::Block(b, _) => b.iter().any(stmt_has_return),
        UiStmt::If {
            then_branch,
            else_branch,
            ..
        } => stmt_has_return(then_branch) || else_branch.as_deref().is_some_and(stmt_has_return),
        UiStmt::Switch { cases, .. } => cases.iter().any(|c| c.stmts.iter().any(stmt_has_return)),
        _ => false,
    }
}

// ---- Component View Analysis (`PUI301`, `PUI310`, `PUI311`, `PUI312`, `PUI320`, `PUI402`, `PUI403`) ----

fn analyze_component_view(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    helpers: &[HelperSummary],
    comp_id: usize,
    readers: &mut Vec<ReaderSite>,
) -> ComponentSummary {
    let mod_id = prog.components[comp_id].module_id;
    let comp_name = prog.components[comp_id].local_name.clone();
    let params = prog.components[comp_id].params.clone();
    let body = prog.components[comp_id].body.clone();

    let is_root_view = prog
        .app
        .as_ref()
        .is_some_and(|a| a.view_sym == ResolvedSymbol::Component(comp_id));

    // Determine domain and Focus/handler-prop bindings in scope!
    let mut focus_vars: BTreeMap<String, (DomainId, Vec<String>, Option<ModelType>)> =
        BTreeMap::new();
    let mut handler_props: BTreeSet<String> = BTreeSet::new();
    let mut props_param_name: Option<String> = None;
    let mut props_focus_fields: BTreeMap<String, (DomainId, Option<ModelType>)> = BTreeMap::new();
    let mut props_handler_fields: BTreeSet<String> = BTreeSet::new();

    if is_root_view {
        if let Some(p0) = params.first()
            && let Some(pname) = p0.ident_name()
        {
            focus_vars.insert(pname.to_owned(), (0, Vec::new(), layout.root_type.clone()));
        }
    } else if let Some(p0) = params.first() {
        let p_fields = extract_component_prop_fields(prog, mod_id, p0);
        for (fname, fty) in &p_fields {
            if matches!(
                fty,
                crate::engine::compiler::ui::ast::UiType::Function { .. }
            ) {
                props_handler_fields.insert(fname.clone());
            } else if let Some(mty) = resolve_focus_prop_model_type(prog, layout, mod_id, fty) {
                let dom = layout.elem_type_to_domain.get(&mty).copied().unwrap_or(0);
                props_focus_fields.insert(fname.clone(), (dom, Some(mty)));
            }
        }
        match &p0.pattern {
            UiBindingPattern::Ident(pname, _) => {
                props_param_name = Some(pname.clone());
            }
            UiBindingPattern::Object(obj_props, _) => {
                for op in obj_props {
                    if let UiBindingPattern::Ident(bname, _) = &op.target {
                        if props_handler_fields.contains(&op.key) {
                            handler_props.insert(bname.clone());
                        } else if let Some((dom, mty)) = props_focus_fields.get(&op.key) {
                            focus_vars.insert(bname.clone(), (*dom, Vec::new(), mty.clone()));
                        }
                    }
                }
            }
            UiBindingPattern::Array(..) => {}
        }
    }

    let mut analyzer = ViewAnalyzer {
        prog,
        layout,
        helpers,
        mod_id,
        comp_id: Some(comp_id),
        comp_name,
        focus_vars,
        derived_reads: BTreeMap::new(),
        handler_props,
        props_param_name,
        props_focus_fields,
        props_handler_fields,
        local_vars: BTreeSet::new(),
        local_fields: Vec::new(),
        reader_ids: Vec::new(),
        child_components: BTreeSet::new(),
        readers,
    };

    analyzer.analyze_stmts(&body);

    ComponentSummary {
        comp_id,
        reader_ids: analyzer.reader_ids,
        child_components: analyzer.child_components,
        local_fields: analyzer.local_fields,
    }
}

fn analyze_subscriptions_fn(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    helpers: &[HelperSummary],
    helper_id: usize,
    readers: &mut Vec<ReaderSite>,
) -> usize {
    let mod_id = prog.helpers[helper_id].module_id;
    let params = prog.helpers[helper_id].params.clone();
    let body = prog.helpers[helper_id].body.clone();
    let mut focus_vars = BTreeMap::new();
    if let Some(p0) = params.first()
        && let Some(pname) = p0.ident_name()
    {
        focus_vars.insert(pname.to_owned(), (0, Vec::new(), layout.root_type.clone()));
    }
    let mut analyzer = ViewAnalyzer {
        prog,
        layout,
        helpers,
        mod_id,
        comp_id: None,
        comp_name: "subscriptions".to_owned(),
        focus_vars,
        derived_reads: BTreeMap::new(),
        handler_props: BTreeSet::new(),
        props_param_name: None,
        props_focus_fields: BTreeMap::new(),
        props_handler_fields: BTreeSet::new(),
        local_vars: BTreeSet::new(),
        local_fields: Vec::new(),
        reader_ids: Vec::new(),
        child_components: BTreeSet::new(),
        readers,
    };
    let mut all_sub_paths: BTreeSet<ModelPath> = BTreeSet::new();
    analyzer.collect_sub_stmts(&body, &mut all_sub_paths);
    let rid = analyzer.readers.len();
    analyzer.readers.push(ReaderSite {
        id: rid,
        domain_id: 0,
        owner_component: None,
        label: "subscriptions".to_owned(),
        paths: all_sub_paths,
    });
    rid
}

pub fn extract_component_prop_fields(
    prog: &LinkedProgram,
    mod_id: ModuleId,
    param: &UiParam,
) -> Vec<(String, crate::engine::compiler::ui::ast::UiType)> {
    let Some(ty) = &param.ty else {
        return Vec::new();
    };
    match ty {
        crate::engine::compiler::ui::ast::UiType::Object(obj) => obj
            .fields
            .iter()
            .map(|f| (f.name.clone(), f.ty.clone()))
            .collect(),
        crate::engine::compiler::ui::ast::UiType::Ref { name, .. } => {
            match prog.resolve_type(mod_id, name) {
                Some(crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                    iid,
                )) => prog.interfaces[iid]
                    .decl
                    .obj
                    .fields
                    .iter()
                    .map(|f| (f.name.clone(), f.ty.clone()))
                    .collect(),
                Some(crate::engine::compiler::ui::module_graph::ResolvedTypeRef::TypeAlias(
                    aid,
                )) => {
                    if let crate::engine::compiler::ui::ast::UiType::Object(obj) =
                        &prog.type_aliases[aid].decl.ty
                    {
                        obj.fields
                            .iter()
                            .map(|f| (f.name.clone(), f.ty.clone()))
                            .collect()
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

pub fn resolve_focus_prop_model_type(
    prog: &LinkedProgram,
    layout: &ModelLayout,
    mod_id: ModuleId,
    ty: &crate::engine::compiler::ui::ast::UiType,
) -> Option<ModelType> {
    let crate::engine::compiler::ui::ast::UiType::Ref {
        name, type_args, ..
    } = ty
    else {
        return None;
    };
    if name != "Focus" {
        return None;
    }
    let inner = type_args.first()?;
    match inner {
        crate::engine::compiler::ui::ast::UiType::Ref { name: iname, .. } => {
            if let Some(crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                iid,
            )) = prog.resolve_type(mod_id, iname)
            {
                let orig = &prog.interfaces[iid].local_name;
                return layout
                    .structs
                    .iter()
                    .find(|s| s.original_name == *orig)
                    .map(|s| ModelType::Struct(s.id));
            }
            layout.root_type.clone()
        }
        crate::engine::compiler::ui::ast::UiType::Array(elem, _) => {
            if let crate::engine::compiler::ui::ast::UiType::Ref { name: ename, .. } = elem.as_ref()
                && let Some(crate::engine::compiler::ui::module_graph::ResolvedTypeRef::Interface(
                    iid,
                )) = prog.resolve_type(mod_id, ename)
            {
                let orig = &prog.interfaces[iid].local_name;
                if let Some(st) = layout.structs.iter().find(|s| s.original_name == *orig) {
                    return Some(ModelType::Array(Box::new(ModelType::Struct(st.id))));
                }
            }
            None
        }
        _ => layout.root_type.clone(),
    }
}

struct ViewAnalyzer<'a> {
    prog: &'a mut LinkedProgram,
    layout: &'a ModelLayout,
    helpers: &'a [HelperSummary],
    mod_id: ModuleId,
    comp_id: Option<usize>,
    comp_name: String,
    focus_vars: BTreeMap<String, (DomainId, Vec<String>, Option<ModelType>)>,
    /// `derived_const_name -> Vec<(DomainId, ModelPath)>`
    derived_reads: BTreeMap<String, Vec<(DomainId, ModelPath)>>,
    handler_props: BTreeSet<String>,
    props_param_name: Option<String>,
    props_focus_fields: BTreeMap<String, (DomainId, Option<ModelType>)>,
    props_handler_fields: BTreeSet<String>,
    local_vars: BTreeSet<String>,
    local_fields: Vec<(String, LocalFieldKind)>,
    reader_ids: Vec<usize>,
    child_components: BTreeSet<usize>,
    readers: &'a mut Vec<ReaderSite>,
}

impl<'a> ViewAnalyzer<'a> {
    fn add_reader(&mut self, label: String, reads: &[(DomainId, ModelPath)]) {
        let mut by_dom: BTreeMap<DomainId, BTreeSet<ModelPath>> = BTreeMap::new();
        for (dom, path) in reads {
            by_dom.entry(*dom).or_default().insert(path.clone());
        }
        for (dom, paths) in by_dom {
            if !paths.is_empty() {
                let id = self.readers.len();
                self.readers.push(ReaderSite {
                    id,
                    domain_id: dom,
                    owner_component: self.comp_id,
                    label: label.clone(),
                    paths,
                });
                self.reader_ids.push(id);
            }
        }
    }

    fn resolve_focus_chain(
        &self,
        expr: &UiExpr,
    ) -> Option<(DomainId, Vec<String>, Option<ModelType>)> {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => self.focus_vars.get(n).cloned(),
            UiExpr::Member { object, prop, .. } => {
                if let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && self.props_param_name.as_deref() == Some(obj_n.as_str())
                    && let Some((dom, mty)) = self.props_focus_fields.get(prop)
                {
                    return Some((*dom, Vec::new(), mty.clone()));
                }
                let (dom, mut chain, mty) = self.resolve_focus_chain(object)?;
                if prop == "length" {
                    return Some((dom, chain, Some(ModelType::Number)));
                }
                chain.push(prop.clone());
                let next_ty = mty.and_then(|t| self.layout.resolve_single_field(&t, prop));
                Some((dom, chain, next_ty))
            }
            UiExpr::Index { object, .. } => {
                let (dom, chain, mty) = self.resolve_focus_chain(object)?;
                let elem_ty = match mty {
                    Some(ModelType::Array(e)) => Some(*e),
                    _ => None,
                };
                Some((dom, chain, elem_ty))
            }
            _ => None,
        }
    }

    fn is_handler_prop_expr(&self, expr: &UiExpr) -> bool {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => self.handler_props.contains(n),
            UiExpr::Member { object, prop, .. } => {
                if let UiExpr::Ident(obj_n, _) = object.peel_parens()
                    && self.props_param_name.as_deref() == Some(obj_n.as_str())
                {
                    return self.props_handler_fields.contains(prop);
                }
                false
            }
            _ => false,
        }
    }

    fn is_non_scalar_focus_expr(&self, expr: &UiExpr) -> bool {
        if let Some((_, _, mty)) = self.resolve_focus_chain(expr) {
            mty.is_none_or(|t| t.is_non_scalar_heap())
        } else {
            false
        }
    }

    fn analyze_stmts(&mut self, stmts: &[UiStmt]) {
        for stmt in stmts {
            match stmt {
                UiStmt::Block(b, _) => self.analyze_stmts(b),
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        let Some(init) = &d.init else {
                            continue;
                        };
                        // 1. Check `const ui = local({ open: false, text: "" })` (`PUI320`, `PUI312`)
                        if let UiExpr::Call {
                            callee, args, span, ..
                        } = init.peel_parens()
                            && let Some(ResolvedSymbol::Intrinsic(IntrinsicKind::Local)) =
                                self.prog.resolve_member_symbol(self.mod_id, callee)
                        {
                            if let UiBindingPattern::Ident(lname, _) = &d.pattern {
                                self.local_vars.insert(lname.clone());
                            }
                            self.validate_local_call(args, *span);
                            continue;
                        }

                        // 2. Check `const { item, onRemove } = props;`
                        if let UiBindingPattern::Object(oprops, _) = &d.pattern
                            && let UiExpr::Ident(rhs_name, _) = init.peel_parens()
                            && self.props_param_name.as_deref() == Some(rhs_name.as_str())
                        {
                            for op in oprops {
                                if let UiBindingPattern::Ident(bname, _) = &op.target {
                                    if self.props_handler_fields.contains(&op.key) {
                                        self.handler_props.insert(bname.clone());
                                    } else if let Some((dom, mty)) =
                                        self.props_focus_fields.get(&op.key)
                                    {
                                        self.focus_vars
                                            .insert(bname.clone(), (*dom, Vec::new(), mty.clone()));
                                    }
                                }
                            }
                            continue;
                        }

                        // 3. Derived `const` value or Focus slice alias
                        let mut expr_reads = Vec::new();
                        self.analyze_view_expr(init, &mut expr_reads, false);
                        if let UiBindingPattern::Ident(vname, _) = &d.pattern {
                            if let Some(fc) = self.resolve_focus_chain(init)
                                && fc.2.as_ref().is_some_and(ModelType::is_non_scalar_heap)
                            {
                                self.focus_vars.insert(vname.clone(), fc);
                            } else {
                                self.derived_reads.insert(vname.clone(), expr_reads);
                            }
                        }
                    }
                }
                UiStmt::Return(Some(e), _) => {
                    let mut reads = Vec::new();
                    self.analyze_view_expr(e, &mut reads, false);
                    if !reads.is_empty() {
                        self.add_reader(format!("{}:return", self.comp_name), &reads);
                    }
                }
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    let mut creads = Vec::new();
                    self.analyze_view_expr(cond, &mut creads, false);
                    self.add_reader(format!("{}:if", self.comp_name), &creads);
                    self.analyze_stmts(std::slice::from_ref(then_branch));
                    if let Some(el) = else_branch {
                        self.analyze_stmts(std::slice::from_ref(el));
                    }
                }
                UiStmt::Switch { disc, cases, .. } => {
                    let mut dreads = Vec::new();
                    self.analyze_view_expr(disc, &mut dreads, false);
                    self.add_reader(format!("{}:switch", self.comp_name), &dreads);
                    for c in cases {
                        if let Some(t) = &c.test {
                            let mut tr = Vec::new();
                            self.analyze_view_expr(t, &mut tr, false);
                            self.add_reader(format!("{}:case", self.comp_name), &tr);
                        }
                        self.analyze_stmts(&c.stmts);
                    }
                }
                UiStmt::Expr(e, _) => {
                    let mut reads = Vec::new();
                    self.analyze_view_expr(e, &mut reads, false);
                }
                _ => {}
            }
        }
    }

    fn validate_local_call(&mut self, args: &[UiCallArg], span: Span) {
        let Some(UiCallArg::Expr(obj_expr)) = args.first() else {
            let ui_sp = self.prog.span_of(self.mod_id, span);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI320",
                ui_sp,
                "`local(...)` expects an object literal of scalar or string fields.",
                "Write `local({ open: false, text: \"\" })`.",
            ));
            return;
        };
        let UiExpr::Object(props, _) = obj_expr.peel_parens() else {
            let ui_sp = self.prog.span_of(self.mod_id, span);
            self.prog.diagnostics.push(UiDiagnostic::error(
                "PUI320",
                ui_sp,
                "`local(...)` initializer must be a flat object literal of numbers, booleans, or strings.",
                "Move complex or dynamic objects into `Model`.",
            ));
            return;
        };
        for p in props {
            let UiObjProp::KeyVal {
                key,
                value,
                span: psp,
                ..
            } = p
            else {
                let ui_sp = self.prog.span_of(self.mod_id, span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI320",
                    ui_sp,
                    "Spread and methods are not allowed in `local({ ... })`.",
                    "List each scalar or string field explicitly.",
                ));
                continue;
            };
            if self.is_non_scalar_focus_expr(value) {
                let ui_sp = self.prog.span_of(self.mod_id, *psp);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI312",
                    ui_sp,
                    format!(
                        "Storing model object `{key}` in `local(...)` lets a model reference escape the view borrow."
                    ),
                    "Store only the item's scalar key/id or a scalar field in `local(...)`.",
                ));
                continue;
            }
            match classify_local_init_expr(value) {
                Some(kind) => self.local_fields.push((key.clone(), kind)),
                None => {
                    let ui_sp = self.prog.span_of(self.mod_id, *psp);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI320",
                        ui_sp,
                        format!(
                            "Invalid `local` field `{key}`: local transient state holds only `number`, `boolean`, or `string`."
                        ),
                        "Move structured objects, arrays, or nullable records to `Model`.",
                    ));
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn analyze_view_expr(
        &mut self,
        expr: &UiExpr,
        reads: &mut Vec<(DomainId, ModelPath)>,
        allow_inline_arrow: bool,
    ) {
        match expr {
            UiExpr::Ident(name, _) => {
                if let Some((dom, chain, _)) = self.focus_vars.get(name) {
                    reads.push((*dom, ModelPath::Field(chain.clone())));
                } else if let Some(dr) = self.derived_reads.get(name) {
                    reads.extend(dr.iter().cloned());
                } else if let Some(ResolvedSymbol::Buffer(bid)) =
                    self.prog.resolve_value(self.mod_id, name)
                {
                    reads.push((0, ModelPath::Buffer(self.prog.buffers[bid].buffer_id)));
                }
            }
            UiExpr::Member { object, prop, .. } => {
                if let Some((dom, mut chain, _)) = self.resolve_focus_chain(object) {
                    if prop == "length" {
                        reads.push((dom, ModelPath::ArrayStructure(chain)));
                    } else {
                        chain.push(prop.clone());
                        reads.push((dom, ModelPath::Field(chain)));
                    }
                } else {
                    self.analyze_view_expr(object, reads, false);
                }
            }
            UiExpr::Index { object, index, .. } => {
                if let Some((dom, chain, _)) = self.resolve_focus_chain(object) {
                    reads.push((dom, ModelPath::ArrayElements(chain.clone())));
                    reads.push((dom, ModelPath::Field(chain)));
                } else if let Some(ResolvedSymbol::Buffer(bid)) =
                    self.prog.resolve_member_symbol(self.mod_id, object)
                {
                    reads.push((0, ModelPath::Buffer(self.prog.buffers[bid].buffer_id)));
                } else {
                    self.analyze_view_expr(object, reads, false);
                }
                self.analyze_view_expr(index, reads, false);
            }
            UiExpr::Assign {
                target,
                value,
                span,
                ..
            } => {
                // View body may NOT mutate state (`PUI301`)!
                let ui_sp = self.prog.span_of(self.mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI301",
                    ui_sp,
                    "Views must be pure and cannot mutate state or local transients during render.",
                    "Perform state changes inside `tx(...)` transactions or event handlers (`onPress={() => ...}`).",
                ));
                self.analyze_view_expr(target, reads, false);
                self.analyze_view_expr(value, reads, false);
            }
            UiExpr::Update {
                expr: inner, span, ..
            } => {
                let ui_sp = self.prog.span_of(self.mod_id, *span);
                self.prog.diagnostics.push(UiDiagnostic::error(
                    "PUI301",
                    ui_sp,
                    "Views must be pure and cannot increment or decrement state during render.",
                    "Move mutations into a `tx(...)` transaction.",
                ));
                self.analyze_view_expr(inner, reads, false);
            }
            UiExpr::Array(elems, _) => {
                for el in elems {
                    match el {
                        UiArrayElem::Spread(sp_expr, sp_span) => {
                            if self.resolve_focus_chain(sp_expr).is_some() {
                                let ui_sp = self.prog.span_of(self.mod_id, *sp_span);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI310",
                                    ui_sp,
                                    "Spreading a model array `[...arr]` in a view materializes a new array of model references, breaking linear tree ownership.",
                                    "Use `<For each={arr} where={...} order={...}>` or `select(arr, { where, order })`.",
                                ));
                            }
                            self.analyze_view_expr(sp_expr, reads, false);
                        }
                        UiArrayElem::Expr(e) => {
                            if self.is_non_scalar_focus_expr(e) {
                                let ui_sp = self.prog.span_of(self.mod_id, e.span());
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI312",
                                    ui_sp,
                                    "Storing a model object inside a new array literal in a view lets a model reference escape.",
                                    "Keep derived values as scalars, strings, or `select(...)` index views.",
                                ));
                            }
                            self.analyze_view_expr(e, reads, false);
                        }
                        UiArrayElem::Hole => {}
                    }
                }
            }
            UiExpr::Arrow {
                params, body, span, ..
            } => {
                if !allow_inline_arrow {
                    // Check if this arrow captures any `Focus` variable (`PUI312`)!
                    if self.arrow_captures_focus(params, body) {
                        let ui_sp = self.prog.span_of(self.mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI312",
                            ui_sp,
                            "A closure in a view cannot capture a `Focus` / model reference.",
                            "Pass handlers directly on `on*` event attributes so the compiler hoists them without closures.",
                        ));
                    }
                }
                match body {
                    UiArrowBody::Expr(e) => self.analyze_view_expr(e, reads, false),
                    UiArrowBody::Block(b) => {
                        for st in b {
                            if let UiStmt::Return(Some(re), _) | UiStmt::Expr(re, _) = st {
                                self.analyze_view_expr(re, reads, false);
                            }
                        }
                    }
                }
            }
            UiExpr::Call {
                callee, args, span, ..
            } => {
                // 1. Check `PUI402`: calling a `tx(...)` in a view body!
                if let Some(ResolvedSymbol::Tx(tid)) =
                    self.prog.resolve_member_symbol(self.mod_id, callee)
                {
                    let tx_name = self.prog.txs[tid].local_name.clone();
                    let ui_sp = self.prog.span_of(self.mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI402",
                        ui_sp,
                        format!(
                            "Transaction `{tx_name}(...)` cannot be dispatched in the body of a view."
                        ),
                        format!(
                            "Wrap the dispatch in an event handler arrow: `() => {tx_name}(...)`."
                        ),
                    ));
                    return;
                }

                // 2. Check `PUI403`: calling a handler prop in a view body!
                if self.is_handler_prop_expr(callee) {
                    let ui_sp = self.prog.span_of(self.mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI403",
                        ui_sp,
                        "Handler prop cannot be called directly in the body of a view.",
                        "Pass the handler prop to an event attribute (`onPress={props.onAction}`) or call it inside an event handler arrow (`onPress={() => props.onAction()}`).",
                    ));
                    return;
                }

                // 3. Check `PUI301`: impure global call (`Date.now()`, `Math.random()`, `ui.*`, etc.)
                if let Some(reason) = is_impure_global_call(self.prog, self.mod_id, callee) {
                    let ui_sp = self.prog.span_of(self.mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "PUI301",
                        ui_sp,
                        format!("View is not pure: {reason}."),
                        "Compute outside results in ports/subscriptions and store the data in `Model`.",
                    ));
                }

                // 4. Check array methods on a model array (`PUI310`, `PUI311`, or valid borrow combinators!)
                if let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                    && let Some((dom, arr_chain, _)) = self.resolve_focus_chain(object)
                {
                    if matches!(
                        prop.as_str(),
                        "map" | "filter" | "slice" | "concat" | "flat" | "flatMap"
                    ) {
                        let ui_sp = self.prog.span_of(self.mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI310",
                            ui_sp,
                            format!(
                                "`arr.{prop}(...)` materializes a new array of model elements, breaking unique tree ownership."
                            ),
                            "Use `<For each={arr} where={...} order={...}>`, `select(arr, { where, order })`, or `count(arr, ...)`.",
                        ));
                        return;
                    }
                    if matches!(
                        prop.as_str(),
                        "sort" | "reverse" | "toSorted" | "toReversed"
                    ) {
                        let ui_sp = self.prog.span_of(self.mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI311",
                            ui_sp,
                            format!("`arr.{prop}(...)` is not allowed on a borrowed model array in a view."),
                            "Use `<For each={arr} order={(a, b) => ...}>` or `select(arr, { order: (a, b) => ... })`.",
                        ));
                        return;
                    }
                    if matches!(
                        prop.as_str(),
                        "push" | "pop" | "shift" | "unshift" | "splice" | "fill" | "copyWithin"
                    ) {
                        let ui_sp = self.prog.span_of(self.mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI301",
                            ui_sp,
                            format!("View cannot call mutating array method `arr.{prop}(...)`."),
                            "Perform model array mutations inside a `tx(...)` transaction.",
                        ));
                        return;
                    }
                    // Valid borrow-only array combinator (`some`, `every`, `includes`, `indexOf`, `find`, `findIndex`, `reduce`)!
                    if matches!(
                        prop.as_str(),
                        "some" | "every" | "includes" | "indexOf" | "find" | "findIndex" | "reduce"
                    ) {
                        reads.push((dom, ModelPath::ArrayStructure(arr_chain.clone())));
                        reads.push((dom, ModelPath::ArrayElements(arr_chain)));
                        for a in args {
                            if let UiCallArg::Expr(e) = a {
                                self.analyze_combinator_callback(e, dom, reads);
                            }
                        }
                        return;
                    }
                }

                // 5. Built-in prelude array combinators (`count`, `sum`, `min`, `max`, `select`)
                if let Some(ResolvedSymbol::Intrinsic(intr)) =
                    self.prog.resolve_member_symbol(self.mod_id, callee)
                    && matches!(
                        intr,
                        IntrinsicKind::Count
                            | IntrinsicKind::Sum
                            | IntrinsicKind::Min
                            | IntrinsicKind::Max
                            | IntrinsicKind::Select
                    )
                {
                    if let Some(UiCallArg::Expr(arr_arg)) = args.first() {
                        if let Some((dom, arr_chain, _)) = self.resolve_focus_chain(arr_arg) {
                            reads.push((dom, ModelPath::ArrayStructure(arr_chain.clone())));
                            reads.push((dom, ModelPath::ArrayElements(arr_chain)));
                            for a in args.iter().skip(1) {
                                if let UiCallArg::Expr(e) = a {
                                    self.analyze_combinator_callback(e, dom, reads);
                                }
                            }
                            return;
                        }
                        self.analyze_view_expr(arr_arg, reads, false);
                    }
                    for a in args.iter().skip(1) {
                        if let UiCallArg::Expr(e) = a {
                            self.analyze_view_expr(e, reads, true);
                        }
                    }
                    return;
                }

                // 6. Helper function call: check call-graph purity (`PUI301`) and inherit parameter read sets!
                if let Some(ResolvedSymbol::Helper(hid)) =
                    self.prog.resolve_member_symbol(self.mod_id, callee)
                {
                    if !self.helpers[hid].is_pure {
                        let ui_sp = self.prog.span_of(self.mod_id, *span);
                        let hname = self.prog.helpers[hid].local_name.clone();
                        let mut diag = UiDiagnostic::error(
                            "PUI301",
                            ui_sp,
                            format!(
                                "View calls impure helper `{hname}(...)`, violating view purity."
                            ),
                            "Ensure helpers called from views only read parameters and compute pure values.",
                        );
                        if let Some((imp_mod, imp_sp, ref reason)) = self.helpers[hid].impure_site {
                            let rel_sp = self.prog.span_of(imp_mod, imp_sp);
                            diag = diag.with_related(
                                rel_sp,
                                format!("`{hname}` is impure here ({reason})"),
                            );
                        }
                        self.prog.diagnostics.push(diag);
                    }
                    for &bid in &self.helpers[hid].buffer_reads {
                        reads.push((0, ModelPath::Buffer(bid)));
                    }
                    for (idx, a) in args.iter().enumerate() {
                        if let UiCallArg::Expr(e) = a {
                            if let Some((dom, prefix, _)) = self.resolve_focus_chain(e)
                                && let Some(p_reads) = self.helpers[hid].param_reads.get(idx)
                            {
                                for pr in p_reads {
                                    reads.push((dom, prefix_model_path(&prefix, pr)));
                                }
                            } else {
                                self.analyze_view_expr(e, reads, false);
                            }
                        }
                    }
                    return;
                }

                self.analyze_view_expr(callee, reads, false);
                for a in args {
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.analyze_view_expr(e, reads, false);
                    }
                }
            }
            UiExpr::Jsx(j) => self.analyze_jsx(j),
            UiExpr::Paren(e, _)
            | UiExpr::NonNull(e, _)
            | UiExpr::TypeAs { expr: e, .. }
            | UiExpr::Unary { expr: e, .. } => self.analyze_view_expr(e, reads, allow_inline_arrow),
            UiExpr::Binary { left, right, .. } => {
                self.analyze_view_expr(left, reads, false);
                self.analyze_view_expr(right, reads, false);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.analyze_view_expr(cond, reads, false);
                self.analyze_view_expr(then_expr, reads, false);
                self.analyze_view_expr(else_expr, reads, false);
            }
            UiExpr::Object(props, _) => {
                for p in props {
                    if let UiObjProp::KeyVal { value, .. } | UiObjProp::Spread { expr: value, .. } =
                        p
                    {
                        self.analyze_view_expr(value, reads, allow_inline_arrow);
                    }
                }
            }
            UiExpr::Template { parts, .. } => {
                for (e, _) in parts {
                    self.analyze_view_expr(e, reads, false);
                }
            }
            _ => {}
        }
    }

    fn analyze_combinator_callback(
        &mut self,
        expr: &UiExpr,
        arr_dom: DomainId,
        reads: &mut Vec<(DomainId, ModelPath)>,
    ) {
        match expr.peel_parens() {
            UiExpr::Arrow { params, body, .. } => {
                let saved = self.focus_vars.clone();
                if let Some(p0) = params.first()
                    && let Some(pn) = p0.ident_name()
                {
                    self.focus_vars
                        .insert(pn.to_owned(), (arr_dom, Vec::new(), None));
                }
                match body {
                    UiArrowBody::Expr(e) => self.analyze_view_expr(e, reads, false),
                    UiArrowBody::Block(b) => {
                        for st in b {
                            if let UiStmt::Return(Some(re), _) | UiStmt::Expr(re, _) = st {
                                self.analyze_view_expr(re, reads, false);
                            }
                        }
                    }
                }
                self.focus_vars = saved;
            }
            UiExpr::Object(props, _) => {
                for p in props {
                    if let UiObjProp::KeyVal { value, .. } = p {
                        self.analyze_combinator_callback(value, arr_dom, reads);
                    }
                }
            }
            other => self.analyze_view_expr(other, reads, false),
        }
    }

    fn arrow_captures_focus(&self, params: &[UiParam], body: &UiArrowBody) -> bool {
        let shadowed: BTreeSet<String> = params
            .iter()
            .filter_map(|p| p.ident_name().map(str::to_owned))
            .collect();
        match body {
            UiArrowBody::Expr(e) => self.expr_mentions_unshadowed_focus(e, &shadowed),
            UiArrowBody::Block(b) => b
                .iter()
                .any(|s| self.stmt_mentions_unshadowed_focus(s, &shadowed)),
        }
    }

    fn stmt_mentions_unshadowed_focus(&self, stmt: &UiStmt, shadowed: &BTreeSet<String>) -> bool {
        match stmt {
            UiStmt::Block(b, _) => b
                .iter()
                .any(|s| self.stmt_mentions_unshadowed_focus(s, shadowed)),
            UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) => {
                self.expr_mentions_unshadowed_focus(e, shadowed)
            }
            UiStmt::Var { decls, .. } => decls.iter().any(|d| {
                d.init
                    .as_ref()
                    .is_some_and(|e| self.expr_mentions_unshadowed_focus(e, shadowed))
            }),
            UiStmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.expr_mentions_unshadowed_focus(cond, shadowed)
                    || self.stmt_mentions_unshadowed_focus(then_branch, shadowed)
                    || else_branch
                        .as_deref()
                        .is_some_and(|el| self.stmt_mentions_unshadowed_focus(el, shadowed))
            }
            _ => false,
        }
    }

    fn expr_mentions_unshadowed_focus(&self, expr: &UiExpr, shadowed: &BTreeSet<String>) -> bool {
        match expr.peel_parens() {
            UiExpr::Ident(n, _) => !shadowed.contains(n) && self.focus_vars.contains_key(n),
            UiExpr::Member { object, .. }
            | UiExpr::Unary { expr: object, .. }
            | UiExpr::Update { expr: object, .. } => {
                self.expr_mentions_unshadowed_focus(object, shadowed)
            }
            UiExpr::Index { object, index, .. } => {
                self.expr_mentions_unshadowed_focus(object, shadowed)
                    || self.expr_mentions_unshadowed_focus(index, shadowed)
            }
            UiExpr::Binary { left, right, .. }
            | UiExpr::Assign {
                target: left,
                value: right,
                ..
            } => {
                self.expr_mentions_unshadowed_focus(left, shadowed)
                    || self.expr_mentions_unshadowed_focus(right, shadowed)
            }
            UiExpr::Call { callee, args, .. } => {
                self.expr_mentions_unshadowed_focus(callee, shadowed)
                    || args.iter().any(|a| match a {
                        UiCallArg::Expr(e) | UiCallArg::Spread(e, _) => {
                            self.expr_mentions_unshadowed_focus(e, shadowed)
                        }
                    })
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn analyze_jsx(&mut self, node: &UiJsxNode) {
        let tag_sym = node
            .tag
            .as_deref()
            .and_then(|t| self.prog.resolve_value(self.mod_id, t));

        if let Some(ResolvedSymbol::Component(child_cid)) = tag_sym {
            self.child_components.insert(child_cid);
        }

        // Handle `<For each={...} key={...} where={...} order={...}>{(item, idx) => ...}</For>`
        // and `<Index each={...}>{(val, idx) => ...}</Index>` specially so row parameter `item` enters its element domain!
        if matches!(
            tag_sym,
            Some(ResolvedSymbol::Intrinsic(
                IntrinsicKind::RegionFor
                    | IntrinsicKind::RegionIndex
                    | IntrinsicKind::RegionVirtualList
            ))
        ) {
            let mut each_elem_dom: Option<(DomainId, Option<ModelType>)> = None;
            for attr in &node.attrs {
                match attr {
                    UiJsxAttr::Named {
                        name,
                        value: UiJsxAttrValue::Expr(e, _),
                        ..
                    } => {
                        if name == "each" {
                            let mut er = Vec::new();
                            if let Some((dom, chain, mty)) = self.resolve_focus_chain(e) {
                                er.push((dom, ModelPath::ArrayStructure(chain.clone())));
                                er.push((dom, ModelPath::ArrayElements(chain)));
                                if let Some(ModelType::Array(elem)) = mty {
                                    let edom = self
                                        .layout
                                        .elem_type_to_domain
                                        .get(elem.as_ref())
                                        .copied()
                                        .unwrap_or(dom);
                                    each_elem_dom = Some((edom, Some(*elem)));
                                }
                            } else {
                                self.analyze_view_expr(e, &mut er, false);
                            }
                            self.add_reader(format!("{}:For.each", self.comp_name), &er);
                        } else if matches!(name.as_str(), "key" | "where" | "order") {
                            let mut ar = Vec::new();
                            let edom = each_elem_dom.as_ref().map_or(0, |(d, _)| *d);
                            self.analyze_combinator_callback(e, edom, &mut ar);
                            self.add_reader(format!("{}:For.{name}", self.comp_name), &ar);
                        } else if !name.starts_with("on") {
                            let mut ar = Vec::new();
                            self.analyze_view_expr(e, &mut ar, false);
                            self.add_reader(format!("{}:For.{name}", self.comp_name), &ar);
                        }
                    }
                    UiJsxAttr::Spread { span, .. } => {
                        let ui_sp = self.prog.span_of(self.mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "SYNTAX",
                            ui_sp,
                            "JSX spread attributes (`{...props}`) are not supported in Perceus-UI.",
                            "Pass explicit named props so props can be flattened into registers and slots at compile time.",
                        ));
                    }
                    _ => {}
                }
            }

            // Row function child `{(item, index) => <Row ... />}`
            for ch in &node.children {
                match ch {
                    UiJsxChild::Element(el) => self.analyze_jsx(el),
                    UiJsxChild::Expr { expr, .. } => {
                        if let UiExpr::Arrow { params, body, .. } = expr.peel_parens() {
                            let saved = self.focus_vars.clone();
                            if let Some(p0) = params.first()
                                && let Some(iname) = p0.ident_name()
                                && let Some((edom, ref ety)) = each_elem_dom
                            {
                                self.focus_vars
                                    .insert(iname.to_owned(), (edom, Vec::new(), ety.clone()));
                            }
                            match body {
                                UiArrowBody::Expr(be) => {
                                    let mut r = Vec::new();
                                    self.analyze_view_expr(be, &mut r, false);
                                    self.add_reader(format!("{}:row", self.comp_name), &r);
                                }
                                UiArrowBody::Block(bs) => self.analyze_stmts(bs),
                            }
                            self.focus_vars = saved;
                        } else {
                            let mut r = Vec::new();
                            self.analyze_view_expr(expr, &mut r, false);
                            self.add_reader(format!("{}:child", self.comp_name), &r);
                        }
                    }
                    UiJsxChild::Text(..) => {}
                }
            }
            return;
        }

        // Standard element, component, or control-flow region (`Show`, `Switch`, `Match`, `Portal`, `Defer`, `ErrorBoundary`)
        let is_show = matches!(
            tag_sym,
            Some(ResolvedSymbol::Intrinsic(IntrinsicKind::RegionShow))
        );
        let mut show_narrowed: Option<(DomainId, Vec<String>, Option<ModelType>)> = None;

        for attr in &node.attrs {
            match attr {
                UiJsxAttr::Named {
                    name,
                    value: UiJsxAttrValue::Expr(e, _),
                    ..
                } => {
                    if is_show
                        && name == "when"
                        && let Some((dom, chain, mty)) = self.resolve_focus_chain(e)
                    {
                        let non_null = match mty {
                            Some(ModelType::Nullable(inner)) => Some(*inner),
                            other => other,
                        };
                        show_narrowed = Some((dom, chain, non_null));
                    }
                    if is_event_attr_name(name) {
                        // Event handlers `onPress={...}`: check `PUI402` if a `tx(...)` was CALLED directly `onPress={toggle(item)}`!
                        if let UiExpr::Call { callee, span, .. } = e.peel_parens() {
                            if let Some(ResolvedSymbol::Tx(tid)) =
                                self.prog.resolve_member_symbol(self.mod_id, callee)
                            {
                                let tx_name = self.prog.txs[tid].local_name.clone();
                                let ui_sp = self.prog.span_of(self.mod_id, *span);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI402",
                                    ui_sp,
                                    format!(
                                        "`{name}={{{tx_name}(...)}}` invokes `{tx_name}` during view rendering instead of on `{name}`."
                                    ),
                                    format!("Pass an arrow handler: `{name}={{() => {tx_name}(...)}}`."),
                                ));
                            } else if self.is_handler_prop_expr(callee) {
                                let ui_sp = self.prog.span_of(self.mod_id, *span);
                                self.prog.diagnostics.push(UiDiagnostic::error(
                                    "PUI403",
                                    ui_sp,
                                    format!(
                                        "`{name}={{props.handler()}}` calls the handler prop during view rendering."
                                    ),
                                    "Pass `props.handler` directly or wrap in `() => props.handler(...)`.",
                                ));
                            }
                        }
                        // Capture slots in hoisted handlers read any referenced Focus scalars!
                        if let UiExpr::Arrow { params, body, .. } = e.peel_parens() {
                            let mut cap_reads = Vec::new();
                            self.collect_handler_capture_reads(params, body, &mut cap_reads);
                            self.add_reader(
                                format!("{}:handler:{name}", self.comp_name),
                                &cap_reads,
                            );
                        }
                    } else {
                        let mut ar = Vec::new();
                        self.analyze_view_expr(e, &mut ar, false);
                        self.add_reader(
                            format!(
                                "{}:{}.{name}",
                                self.comp_name,
                                node.tag.as_deref().unwrap_or("frag")
                            ),
                            &ar,
                        );
                    }
                }
                UiJsxAttr::Named {
                    value: UiJsxAttrValue::Jsx(j),
                    ..
                } => self.analyze_jsx(j),
                UiJsxAttr::Spread { span, .. } => {
                    let ui_sp = self.prog.span_of(self.mod_id, *span);
                    self.prog.diagnostics.push(UiDiagnostic::error(
                        "SYNTAX",
                        ui_sp,
                        "JSX spread attributes (`{...props}`) are not supported in Perceus-UI.",
                        "Pass explicit named props.",
                    ));
                }
                _ => {}
            }
        }

        for ch in &node.children {
            match ch {
                UiJsxChild::Element(el) => self.analyze_jsx(el),
                UiJsxChild::Expr {
                    is_spread,
                    expr,
                    span,
                } => {
                    if *is_spread {
                        let ui_sp = self.prog.span_of(self.mod_id, *span);
                        self.prog.diagnostics.push(UiDiagnostic::error(
                            "PUI310",
                            ui_sp,
                            "JSX child spread `{...children}` is not supported in Perceus-UI.",
                            "Render lists with `<For each={...}>` or pass a `Slot`.",
                        ));
                        continue;
                    }
                    // Parameterized slot / `<Show when={m.user}>{(user) => ...}</Show>` function child!
                    if let UiExpr::Arrow { params, body, .. } = expr.peel_parens() {
                        let saved = self.focus_vars.clone();
                        if let Some(p0) = params.first()
                            && let Some(pname) = p0.ident_name()
                        {
                            if let Some(ref narrowed) = show_narrowed {
                                self.focus_vars.insert(pname.to_owned(), narrowed.clone());
                            } else {
                                self.focus_vars
                                    .insert(pname.to_owned(), (0, Vec::new(), None));
                            }
                        }
                        match body {
                            UiArrowBody::Expr(be) => {
                                let mut r = Vec::new();
                                self.analyze_view_expr(be, &mut r, false);
                                self.add_reader(format!("{}:slot", self.comp_name), &r);
                            }
                            UiArrowBody::Block(bs) => self.analyze_stmts(bs),
                        }
                        self.focus_vars = saved;
                    } else {
                        let mut cr = Vec::new();
                        self.analyze_view_expr(expr, &mut cr, false);
                        self.add_reader(format!("{}:text_or_expr", self.comp_name), &cr);
                    }
                }
                UiJsxChild::Text(..) => {}
            }
        }
    }

    fn collect_handler_capture_reads(
        &mut self,
        params: &[UiParam],
        body: &UiArrowBody,
        reads: &mut Vec<(DomainId, ModelPath)>,
    ) {
        let shadowed: BTreeSet<String> = params
            .iter()
            .filter_map(|p| p.ident_name().map(str::to_owned))
            .collect();
        match body {
            UiArrowBody::Expr(e) => self.collect_handler_expr_reads(e, &shadowed, reads),
            UiArrowBody::Block(b) => {
                for s in b {
                    self.collect_handler_stmt_reads(s, &shadowed, reads);
                }
            }
        }
    }

    fn collect_handler_stmt_reads(
        &mut self,
        stmt: &UiStmt,
        shadowed: &BTreeSet<String>,
        reads: &mut Vec<(DomainId, ModelPath)>,
    ) {
        match stmt {
            UiStmt::Block(b, _) => {
                for s in b {
                    self.collect_handler_stmt_reads(s, shadowed, reads);
                }
            }
            UiStmt::Var { decls, .. } => {
                for d in decls {
                    if let Some(e) = &d.init {
                        self.collect_handler_expr_reads(e, shadowed, reads);
                    }
                }
            }
            UiStmt::Expr(e, _) | UiStmt::Return(Some(e), _) => {
                self.collect_handler_expr_reads(e, shadowed, reads);
            }
            UiStmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.collect_handler_expr_reads(cond, shadowed, reads);
                self.collect_handler_stmt_reads(then_branch, shadowed, reads);
                if let Some(el) = else_branch {
                    self.collect_handler_stmt_reads(el, shadowed, reads);
                }
            }
            _ => {}
        }
    }

    fn collect_handler_expr_reads(
        &mut self,
        expr: &UiExpr,
        shadowed: &BTreeSet<String>,
        reads: &mut Vec<(DomainId, ModelPath)>,
    ) {
        match expr.peel_parens() {
            UiExpr::Call { callee, args, .. } => {
                let is_tx = matches!(
                    self.prog.resolve_member_symbol(self.mod_id, callee),
                    Some(ResolvedSymbol::Tx(_))
                );
                for (i, a) in args.iter().enumerate() {
                    // First argument of a `tx` dispatch is the lens target, not a scalar capture read!
                    if is_tx && i == 0 {
                        continue;
                    }
                    {
                        let (UiCallArg::Expr(e) | UiCallArg::Spread(e, _)) = a;
                        self.collect_handler_expr_reads(e, shadowed, reads);
                    }
                }
            }
            UiExpr::Member { object, prop, .. } => {
                if let Some((dom, mut chain, _)) = self.resolve_focus_chain(object) {
                    if let UiExpr::Ident(root_n, _) = object.peel_parens()
                        && shadowed.contains(root_n)
                    {
                        return;
                    }
                    chain.push(prop.clone());
                    reads.push((dom, ModelPath::Field(chain)));
                } else {
                    self.collect_handler_expr_reads(object, shadowed, reads);
                }
            }
            UiExpr::Ident(n, _) => {
                if !shadowed.contains(n)
                    && let Some(dr) = self.derived_reads.get(n)
                {
                    reads.extend(dr.iter().cloned());
                }
            }
            UiExpr::Binary { left, right, .. }
            | UiExpr::Assign {
                target: left,
                value: right,
                ..
            } => {
                self.collect_handler_expr_reads(left, shadowed, reads);
                self.collect_handler_expr_reads(right, shadowed, reads);
            }
            UiExpr::Unary { expr: inner, .. } => {
                self.collect_handler_expr_reads(inner, shadowed, reads);
            }
            UiExpr::Cond {
                cond,
                then_expr,
                else_expr,
                ..
            } => {
                self.collect_handler_expr_reads(cond, shadowed, reads);
                self.collect_handler_expr_reads(then_expr, shadowed, reads);
                self.collect_handler_expr_reads(else_expr, shadowed, reads);
            }
            UiExpr::Template { parts, .. } => {
                for (e, _) in parts {
                    self.collect_handler_expr_reads(e, shadowed, reads);
                }
            }
            _ => {}
        }
    }

    fn collect_sub_stmts(&mut self, stmts: &[UiStmt], out: &mut BTreeSet<ModelPath>) {
        let mut r = Vec::new();
        for s in stmts {
            match s {
                UiStmt::Block(b, _) => self.collect_sub_stmts(b, out),
                UiStmt::If {
                    cond,
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.analyze_view_expr(cond, &mut r, false);
                    self.collect_sub_stmts(std::slice::from_ref(then_branch), out);
                    if let Some(el) = else_branch {
                        self.collect_sub_stmts(std::slice::from_ref(el), out);
                    }
                }
                UiStmt::Expr(e, _) => {
                    // Check `sub.every(ms, cb, opts)` / `sub.task(Port.req(...), cb, opts)` — don't flag handler arrow or task descriptor!
                    if let UiExpr::Call { callee, args, .. } = e.peel_parens()
                        && let UiExpr::Member { object, prop, .. } = callee.peel_parens()
                        && matches!(object.peel_parens(), UiExpr::Ident(..))
                        && !self.focus_vars.contains_key(match object.peel_parens() {
                            UiExpr::Ident(n, _) => n.as_str(),
                            _ => "",
                        })
                    {
                        for (ai, a) in args.iter().enumerate() {
                            if let UiCallArg::Expr(ae) = a {
                                if let UiExpr::Arrow { params, body, .. } = ae.peel_parens() {
                                    self.collect_handler_capture_reads(params, body, &mut r);
                                } else if prop == "task"
                                    && ai == 0
                                    && let UiExpr::Call { args: p_args, .. } = ae.peel_parens()
                                {
                                    for pa in p_args {
                                        if let UiCallArg::Expr(pae) = pa {
                                            self.analyze_view_expr(pae, &mut r, true);
                                        }
                                    }
                                } else {
                                    self.analyze_view_expr(ae, &mut r, true);
                                }
                            }
                        }
                    } else {
                        self.analyze_view_expr(e, &mut r, true);
                    }
                }
                UiStmt::Var { decls, .. } => {
                    for d in decls {
                        if let Some(init) = &d.init {
                            self.analyze_view_expr(init, &mut r, true);
                        }
                    }
                }
                _ => {}
            }
        }
        for (dom, p) in r {
            if dom == 0 {
                out.insert(p);
            }
        }
    }
}

fn classify_local_init_expr(expr: &UiExpr) -> Option<LocalFieldKind> {
    match expr.peel_parens() {
        UiExpr::Number(..) => Some(LocalFieldKind::Number),
        UiExpr::Bool(..) => Some(LocalFieldKind::Boolean),
        UiExpr::String(..) | UiExpr::Template { .. } => Some(LocalFieldKind::String),
        UiExpr::Unary {
            op, expr: inner, ..
        } => match op {
            UnaryOp::Plus | UnaryOp::Minus => (classify_local_init_expr(inner)
                == Some(LocalFieldKind::Number))
            .then_some(LocalFieldKind::Number),
            UnaryOp::Not => Some(LocalFieldKind::Boolean),
            _ => None,
        },
        _ => None,
    }
}

#[must_use]
pub fn is_event_attr_name(name: &str) -> bool {
    name.len() >= 3 && name.starts_with("on") && name.as_bytes()[2].is_ascii_uppercase()
}
