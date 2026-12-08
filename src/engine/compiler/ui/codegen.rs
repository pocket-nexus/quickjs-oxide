//! Unified TypeScript script assembly (embedded Perceus-UI v1 Protocol kernel +
//! model codecs + transactions + incremental/reference views + `.host.ts` modules),
//! `.oxc` bytecode compilation, and the `PUI801` / `PUI802` Perceus ownership gate
//! (`docs/perceus-ui/implementation.md` Sections 6, 7).
#![allow(dead_code)]

use std::collections::BTreeMap;

use crate::engine::api::image::{
    DebugInfoMode, DeclaredOwnership, PerceusFunctionReport, compile_script_image_with_reports,
};
use crate::engine::compiler::lexer::Span;
use crate::engine::compiler::ui::diag::{UiDiagnostic, UiSeverity, push_json_escaped};
use crate::engine::compiler::ui::dirty::DirtyAllocation;
use crate::engine::compiler::ui::model::{ModelLayout, emit_schemas_and_codecs_ts};
use crate::engine::compiler::ui::module_graph::{LinkedProgram, ModuleId, ResolvedSymbol};
use crate::engine::compiler::ui::report::{
    DirtyClassReport, DirtyDomainReport, TxReportEntry, UiBuildReport,
};
use crate::engine::compiler::ui::summary::ModelPath;
use crate::engine::compiler::ui::tx::{CompiledTransactions, quote_js_str};
use crate::engine::compiler::ui::view::{CompiledViews, HostEncoding};

/// Assembled & verified build artifacts for a Perceus-UI application.
#[derive(Clone, Debug)]
pub struct AssembledUiArtifact {
    pub oxc_bytes: Vec<u8>,
    pub generated_ts_debug: String,
    pub styles_bin: Vec<u8>,
    pub style_manifest_json: String,
    pub app_manifest_json: String,
    pub build_report: UiBuildReport,
    pub perceus_reports: Vec<String>,
}

/// Assemble the full TypeScript unit, compile it to `.oxc` bytecode through the engine's
/// native TypeScript + Perceus compiler, and verify all `PUI801` / `PUI802` obligations!
#[allow(clippy::too_many_arguments)]
pub fn assemble_and_compile_oxc(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    tx_out: &CompiledTransactions,
    view_out: &CompiledViews,
    host_encoding: HostEncoding,
    verify_perceus_gate: bool,
    perceus_enabled: bool,
) -> Option<AssembledUiArtifact> {
    let mut ts = String::with_capacity(32_768);

    // 1. Host `ui` handle + `.host.ts` module code + style table pre-seeding (`protocol.md` Section 1)
    emit_host_and_style_preseed(&mut ts, prog, view_out);

    // Wrap runtime kernel, codecs, transactions, views, and mount in a strict lexical IIFE
    // so every helper is a static single-assignment lexical binding (enabling inter-function
    // Perceus `CallLinear` & `CallBorrow` and O(1) closure dispatch instead of global lookups).
    ts.push_str("(() => {\n\"use strict\";\n");

    // 2. Embedded Perceus-UI v1 Protocol runtime kernel
    emit_runtime_kernel(&mut ts, prog, dirty, host_encoding);

    // 3. Model `PackedStruct` interfaces + pure-borrowing `encode`/`decode`/`clone` codecs
    ts.push_str(&emit_schemas_and_codecs_ts(layout));
    ts.push('\n');

    // 4. Constants, numeric workspace `buffer(...)`s, pure helpers, `init()`, transactions, and `__pui_step`
    ts.push_str(&tx_out.ts_code);
    ts.push('\n');

    // 5. Hoisted event handlers, subscriptions, and `__pui_view_entry`
    ts.push_str(&view_out.ts_code);
    ts.push('\n');

    // 6. Protocol v1 lifecycle wrappers (`checkpoint`, `recover`, `encode`, `decode`, `ui.__pui_mount`)
    let mut extra_obligations = Vec::new();
    emit_protocol_mount_footer(&mut ts, prog, layout, &mut extra_obligations);

    ts.push_str("})();\n");

    // Abort before `.oxc` compilation if any earlier front-end/dialect error diagnostic was emitted
    if prog
        .diagnostics
        .iter()
        .any(|d| d.severity == UiSeverity::Error)
    {
        return None;
    }

    let entry_filename = prog
        .modules
        .get(prog.entry_module)
        .map_or("__pui_bundle.ts", |m| m.logical_path.as_str());
    let bundle_ts_name = format!("{entry_filename}.__pui_bundle.ts");

    let mut all_obligations = Vec::new();
    all_obligations.extend(tx_out.ownership_obligations.iter().cloned());
    all_obligations.extend(view_out.ownership_obligations.iter().cloned());
    all_obligations.extend(extra_obligations);

    let declared_contracts: Vec<(String, DeclaredOwnership)> = if perceus_enabled && verify_perceus_gate {
        all_obligations
            .iter()
            .map(|(fn_name, _, _, expect_unique)| {
                let contract = if *expect_unique {
                    DeclaredOwnership::TreeUniqueInOut
                } else {
                    DeclaredOwnership::TreeBorrow
                };
                (fn_name.clone(), contract)
            })
            .collect()
    } else {
        Vec::new()
    };

    let (oxc_bytes, raw_diags, fn_reports) = match compile_script_image_with_reports(
        ts.as_bytes(),
        &bundle_ts_name,
        DebugInfoMode::StripSource,
        perceus_enabled,
        perceus_enabled,
        perceus_enabled,
        &declared_contracts,
    ) {
        Ok(res) => res,
        Err(err_msg) => {
            let entry_sp = prog
                .app
                .as_ref()
                .map(|a| prog.span_of(a.module_id, a.span))
                .unwrap_or_else(|| {
                    crate::engine::compiler::ui::diag::UiSpan::point(entry_filename, 1, 1)
                });
            let code = if err_msg.contains("limit")
                || err_msg.contains("overflow")
                || err_msg.contains("too many")
                || err_msg.contains("register")
            {
                "PUI802"
            } else {
                "PUI801"
            };
            prog.diagnostics.push(UiDiagnostic::error(
                code,
                entry_sp,
                format!("Backend bytecode compilation failed: {err_msg}"),
                "Split large expressions or simplify model/component structure.".to_owned(),
            ));
            return None;
        }
    };

    // 7. `PUI801` Ownership Verification Gate: check every step/tx (`TreeUniqueInOut`) and
    // view/codec/checkpoint/subscription (`TreeBorrow`) obligation against structured
    // `PerceusFunctionReport` (`E1`)!
    let mut reports_by_name: BTreeMap<String, &PerceusFunctionReport> = BTreeMap::new();
    for rep in &fn_reports {
        reports_by_name.insert(rep.function_name.clone(), rep);
    }
    let parsed_warnings = parse_perceus_warnings(&raw_diags);

    if verify_perceus_gate {
        for (fn_name, orig_mod, orig_span, expect_unique) in &all_obligations {
            if let Some(rep) = reports_by_name.get(fn_name) {
                let first_issue = rep.issues.first().map(|i| i.message.clone());
                if *expect_unique && (!rep.granted_unique || rep.subtree_object_escapes > 0) {
                    let reason = first_issue
                        .or_else(|| parsed_warnings.get(fn_name).cloned())
                        .unwrap_or_else(|| {
                            "Perceus planner could not prove unique in-place reuse".to_owned()
                        });
                    let sp = prog.span_of(*orig_mod, *orig_span);
                    prog.diagnostics.push(UiDiagnostic::error(
                        "PUI801",
                        sp,
                        format!(
                            "Transaction/step function `{fn_name}` failed Perceus in-place ownership qualification (`unique={}`, `subtree_escapes={}`: {reason}).",
                            rep.granted_unique, rep.subtree_object_escapes
                        ),
                        "Ensure every path mutates or returns the draft linearly without sharing non-scalar references.".to_owned(),
                    ));
                } else if !*expect_unique
                    && ((rep.borrow_args & 1) == 0 || rep.subtree_object_escapes > 0)
                {
                    let reason = first_issue
                        .or_else(|| parsed_warnings.get(fn_name).cloned())
                        .unwrap_or_else(|| {
                            "model/focus parameter escaped borrow analysis".to_owned()
                        });
                    let sp = prog.span_of(*orig_mod, *orig_span);
                    prog.diagnostics.push(UiDiagnostic::error(
                        "PUI801",
                        sp,
                        format!(
                            "View/borrowing function `{fn_name}` failed Perceus read-only borrow qualification (`borrow=0x{:x}`, `subtree_escapes={}`: {reason}).",
                            rep.borrow_args, rep.subtree_object_escapes
                        ),
                        "Ensure the function only reads fields of `Focus<T>` and never stores, destructures, or captures model references.".to_owned(),
                    ));
                }
            }
        }
    }

    if prog
        .diagnostics
        .iter()
        .any(|d| d.severity == UiSeverity::Error)
    {
        return None;
    }

    let qualified_count = fn_reports
        .iter()
        .filter(|r| !r.is_root && (r.granted_unique || r.borrow_args != 0))
        .count();

    let styles_bin = view_out.styles.to_dcst_bytes();
    let style_manifest_json = view_out.styles.to_manifest_json();
    let req_caps: Vec<String> = view_out.required_capabilities.iter().cloned().collect();
    let app_manifest_json = build_app_manifest_json(&layout.schema_hash, &req_caps, tx_out);

    let build_report = build_report_struct(
        layout,
        dirty,
        tx_out,
        view_out,
        oxc_bytes.len(),
        styles_bin.len(),
        qualified_count,
    );

    Some(AssembledUiArtifact {
        oxc_bytes,
        generated_ts_debug: ts,
        styles_bin,
        style_manifest_json,
        app_manifest_json,
        build_report,
        perceus_reports: raw_diags,
    })
}

fn emit_host_and_style_preseed(out: &mut String, prog: &LinkedProgram, view_out: &CompiledViews) {
    out.push_str("const ui: any = (globalThis as any).ui;\n");

    // Emit `.host.ts` modules (stripping `import` lines and leading `export ` prefixes)
    for m in &prog.modules {
        if m.ast.is_host {
            out.push_str(&format!("// --- host module: {} ---\n", m.logical_path));
            out.push_str(&strip_host_module_syntax(&m.ast.source));
            out.push('\n');
        }
    }

    // Pre-seed `ui.__styleId` in exact compile-time `CompiledStyleTable` order `0..N`
    // so `Optimized` and `Reference` assign identical `styleId` integers across all branches!
    if !view_out.styles.entries.is_empty() {
        out.push_str("if (ui && typeof ui.__styleId === \"function\") {\n");
        for cls in &view_out.styles.entries {
            out.push_str(&format!("  ui.__styleId({});\n", quote_js_str(cls)));
        }
        out.push_str("}\n");
    }
}

fn strip_host_module_syntax(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("import ") {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("export default ") {
            out.push_str(rest);
            out.push('\n');
        } else if let Some(rest) = trimmed.strip_prefix("export ") {
            out.push_str(rest);
            out.push('\n');
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn emit_runtime_kernel(
    out: &mut String,
    prog: &LinkedProgram,
    dirty: &DirtyAllocation,
    host_encoding: HostEncoding,
) {
    let root_words = dirty.domains[0].word_count.max(1);
    let num_domains = dirty.domains.len().max(1);

    // Port capability & operation lookup tables
    let mut port_caps = Vec::with_capacity(prog.ports.len());
    let mut port_ops = Vec::with_capacity(prog.ports.len());
    for p in &prog.ports {
        port_caps.push(quote_js_str(&p.capability));
        let ops: Vec<String> = p.members.iter().map(|m| quote_js_str(&m.name)).collect();
        port_ops.push(format!("[{}]", ops.join(", ")));
    }

    out.push_str(&format!(
        "const __PUI_PORT_CAPS: string[] = [{}];\nconst __PUI_PORT_OPS: string[][] = [{}];\n",
        port_caps.join(", "),
        port_ops.join(", ")
    ));

    out.push_str(&format!(
        r#"const __PUI_DIRTY = new Int32Array({root_words});
const __PUI_EDOM_DIRTY = new Int32Array({num_domains});
for (let __di = 0; __di < {root_words}; __di++) __PUI_DIRTY[__di] = 2147483647;
for (let __edi = 0; __edi < {num_domains}; __edi++) __PUI_EDOM_DIRTY[__edi] = 2147483647;
let __pui_local_dirty = 0;
let __pui_defer_pending = 0;
let __pui_view_pass = 0;

// Dirty-row tracking per root array field
const __PUI_DROWS_IDX: number[][] = [];
const __PUI_DROWS_MASK: number[][] = [];
function __pui_markDirtyRow(slot: number, rowIdx: number, mask: number): void {{
  while (__PUI_DROWS_IDX.length <= slot) {{ __PUI_DROWS_IDX.push([]); __PUI_DROWS_MASK.push([]); }}
  const idxs = __PUI_DROWS_IDX[slot];
  const masks = __PUI_DROWS_MASK[slot];
  for (let i = 0; i < idxs.length; i++) {{
    if (idxs[i] === rowIdx) {{ masks[i] = masks[i] | mask; return; }}
  }}
  idxs.push(rowIdx);
  masks.push(mask);
}}
function __pui_dirtyRowCount(slot: number): number {{
  return slot < __PUI_DROWS_IDX.length ? __PUI_DROWS_IDX[slot].length : 0;
}}
function __pui_dirtyRowIdx(slot: number, k: number): number {{
  return __PUI_DROWS_IDX[slot][k];
}}
function __pui_dirtyRowMask(slot: number, k: number): number {{
  return __PUI_DROWS_MASK[slot][k];
}}
function __pui_clearDirty(): void {{
  for (let i = 0; i < {root_words}; i++) __PUI_DIRTY[i] = 0;
  for (let i = 0; i < {num_domains}; i++) __PUI_EDOM_DIRTY[i] = 0;
  for (let i = 0; i < __PUI_DROWS_IDX.length; i++) {{ __PUI_DROWS_IDX[i].length = 0; __PUI_DROWS_MASK[i].length = 0; }}
  __pui_local_dirty = 0;
}}
function __pui_markAllDirty(): void {{
  for (let i = 0; i < {root_words}; i++) __PUI_DIRTY[i] = 2147483647;
  for (let i = 0; i < {num_domains}; i++) __PUI_EDOM_DIRTY[i] = 2147483647;
}}

// Pure-borrowing JSON string escaper for generated `encode_*` codecs
function __pui_esc_str(s: string): string {{
  let out = "\"";
  for (let i = 0; i < s.length; i++) {{
    const c = s.charCodeAt(i);
    if (c === 34) out += "\\\"";
    else if (c === 92) out += "\\\\";
    else if (c === 10) out += "\\n";
    else if (c === 13) out += "\\r";
    else if (c === 9) out += "\\t";
    else if (c < 32) {{
      const hex = c.toString(16);
      out += c < 16 ? ("\\u000" + hex) : ("\\u00" + hex);
    }} else out += s.charAt(i);
  }}
  return out + "\"";
}}

// Ring Message Queue (zero heap object per message; parallel scalar & string argument stores)
const __PUI_Q_CAP = 256;
const __PUI_Q_MASK = 255;
const __PUI_Q_TX = new Int32Array(256);
const __PUI_Q_LENS = new Int32Array(256);
const __PUI_Q_RKN = new Float64Array(256);
const __PUI_Q_RKS: string[] = new Array(256).fill("");
const __PUI_Q_HINT = new Int32Array(256);
const __PUI_Q_NBASE = new Int32Array(256);
const __PUI_Q_SBASE = new Int32Array(256);
let __PUI_Q_NUMS: number[] = [];
let __PUI_Q_STRS: string[] = [];
let __pui_q_head = 0;
let __pui_q_count = 0;
let __pui_cur_tx = 0;
let __pui_cur_lens = 0;
let __pui_cur_rk_num = 0;
let __pui_cur_rk_str = "";
let __pui_cur_hint = -1;
let __pui_dropped_row_msgs = 0;
const __PUI_TX_ONUM = new Float64Array(64);
const __PUI_TX_OSTR: string[] = new Array(64).fill("");

function __pui_q_push(txId: number, lens: number, rkn: number, rks: string, rh: number, nums: number[], strs: string[]): void {{
  if (__pui_q_count >= __PUI_Q_CAP) {{
    __pui_reportError("Perceus-UI message queue overflow (256); dropping oldest message");
    __pui_q_head = (__pui_q_head + 1) & __PUI_Q_MASK;
    __pui_q_count--;
  }}
  const slot = (__pui_q_head + __pui_q_count) & __PUI_Q_MASK;
  __PUI_Q_TX[slot] = txId;
  __PUI_Q_LENS[slot] = lens;
  __PUI_Q_RKN[slot] = rkn;
  __PUI_Q_RKS[slot] = rks;
  __PUI_Q_HINT[slot] = rh;
  __PUI_Q_NBASE[slot] = __PUI_Q_NUMS.length;
  for (let i = 0; i < nums.length; i++) __PUI_Q_NUMS.push(nums[i]);
  __PUI_Q_SBASE[slot] = __PUI_Q_STRS.length;
  for (let i = 0; i < strs.length; i++) __PUI_Q_STRS.push(strs[i]);
  __pui_q_count++;
}}
function __pui_q_pop_n(n: number): void {{
  if (n >= __pui_q_count) {{
    __pui_q_head = 0;
    __pui_q_count = 0;
    __PUI_Q_NUMS.length = 0;
    __PUI_Q_STRS.length = 0;
  }} else {{
    __pui_q_head = (__pui_q_head + n) & __PUI_Q_MASK;
    __pui_q_count -= n;
  }}
}}
function __pui_q_clear(): void {{
  __pui_q_head = 0;
  __pui_q_count = 0;
  __PUI_Q_NUMS.length = 0;
  __PUI_Q_STRS.length = 0;
}}

// Component Instance Slot Banks (`NODES`, `NUMS` init `NaN`, `CAP_NUM`, `CAP_STR`, `LOC_NUM`, `LOC_STR`)
let __PUI_NODES: number[] = [0];
let __PUI_NUMS: number[] = [NaN];
let __PUI_CAP_NUM: number[] = [0];
let __PUI_CAP_STR: string[] = [""];
let __PUI_LOC_NUM: number[] = [0];
let __PUI_LOC_STR: string[] = [""];
const __PUI_INST_NB: number[] = [0];
const __PUI_INST_NN: number[] = [0];
const __PUI_INST_QB: number[] = [0];
const __PUI_INST_CNB: number[] = [0];
const __PUI_INST_CSB: number[] = [0];
const __PUI_INST_LNB: number[] = [0];
const __PUI_INST_LSB: number[] = [0];

function __pui_allocInst(nNodes: number, nNums: number, nCapN: number, nCapS: number, nLocN: number, nLocS: number): number {{
  const id = __PUI_INST_NB.length;
  const nb = __PUI_NODES.length;
  for (let i = 0; i < nNodes; i++) __PUI_NODES.push(0);
  const qb = __PUI_NUMS.length;
  for (let i = 0; i < nNums; i++) __PUI_NUMS.push(NaN);
  const cnb = __PUI_CAP_NUM.length;
  for (let i = 0; i < nCapN; i++) __PUI_CAP_NUM.push(0);
  const csb = __PUI_CAP_STR.length;
  for (let i = 0; i < nCapS; i++) __PUI_CAP_STR.push("");
  const lnb = __PUI_LOC_NUM.length;
  for (let i = 0; i < nLocN; i++) __PUI_LOC_NUM.push(0);
  const lsb = __PUI_LOC_STR.length;
  for (let i = 0; i < nLocS; i++) __PUI_LOC_STR.push("");
  __PUI_INST_NB.push(nb);
  __PUI_INST_NN.push(nNodes);
  __PUI_INST_QB.push(qb);
  __PUI_INST_CNB.push(cnb);
  __PUI_INST_CSB.push(csb);
  __PUI_INST_LNB.push(lnb);
  __PUI_INST_LSB.push(lsb);
  return id;
}}
function __pui_allocSubCap(nCapN: number, nCapS: number): number {{
  return __pui_allocInst(0, 0, nCapN, nCapS, 0, 0);
}}

// Parent/children tree mirror, hit-handler table & debugName directory
const __PUI_PARENT: number[] = [];
const __PUI_CHILDREN: number[][] = [];
const __PUI_HITS: any[] = [];
const __PUI_FOCUSABLE: number[] = [];
const __PUI_DEBUG_NAMES: any = new Map();
let __pui_focused_idx = -1;

function __pui_treeInsert(parent: number, child: number, anchor: number): void {{
  const oldP = __PUI_PARENT[child] || 0;
  if (oldP > 0 && __PUI_CHILDREN[oldP]) {{
    const oarr = __PUI_CHILDREN[oldP];
    const oi = oarr.indexOf(child);
    if (oi >= 0) oarr.splice(oi, 1);
  }}
  __PUI_PARENT[child] = parent;
  let arr = __PUI_CHILDREN[parent];
  if (!arr) {{ arr = []; __PUI_CHILDREN[parent] = arr; }}
  if (anchor > 0) {{
    const ai = arr.indexOf(anchor);
    if (ai >= 0) {{ arr.splice(ai, 0, child); return; }}
  }}
  arr.push(child);
}}
function __pui_treeRemove(parent: number, child: number): void {{
  if (__PUI_PARENT[child] === parent) __PUI_PARENT[child] = 0;
  const arr = __PUI_CHILDREN[parent];
  if (arr) {{
    const i = arr.indexOf(child);
    if (i >= 0) arr.splice(i, 1);
  }}
}}
function __pui_treeDestroy(id: number): void {{
  const oldP = __PUI_PARENT[id] || 0;
  if (oldP > 0 && __PUI_CHILDREN[oldP]) {{
    const oarr = __PUI_CHILDREN[oldP];
    const oi = oarr.indexOf(id);
    if (oi >= 0) oarr.splice(oi, 1);
  }}
  __PUI_PARENT[id] = -1;
  const kids = __PUI_CHILDREN[id];
  if (kids) {{
    for (let i = 0; i < kids.length; i++) {{
      __PUI_PARENT[kids[i]] = -1;
      __pui_cleanupSubtreeMeta(kids[i]);
    }}
    kids.length = 0;
  }}
}}

function __pui_bindHit(nodeId: number, evKind: number, hid: number, cinst: number): void {{
  if (nodeId <= 0) return;
  let rec = __PUI_HITS[nodeId];
  if (!rec) {{ rec = {{}}; __PUI_HITS[nodeId] = rec; }}
  rec[evKind] = [hid, cinst];
}}
function __pui_regFocusable(nodeId: number, on: number): void {{
  const idx = __PUI_FOCUSABLE.indexOf(nodeId);
  if (on !== 0 && idx < 0) __PUI_FOCUSABLE.push(nodeId);
  else if (on === 0 && idx >= 0) __PUI_FOCUSABLE.splice(idx, 1);
}}
function __pui_setDebugName(nodeId: number, name: string): void {{
  __PUI_DEBUG_NAMES.set(nodeId, name);
}}
function __pui_cleanupSubtreeMeta(nodeId: number): void {{
  __PUI_HITS[nodeId] = undefined;
  __PUI_DEBUG_NAMES.delete(nodeId);
  const fidx = __PUI_FOCUSABLE.indexOf(nodeId);
  if (fidx >= 0) __PUI_FOCUSABLE.splice(fidx, 1);
}}
function __pui_resetAllForRefRebuild(): void {{
  __PUI_HITS.length = 0;
  __PUI_FOCUSABLE.length = 0;
  __PUI_PARENT.length = 0;
  __PUI_CHILDREN.length = 0;
  __PUI_DEBUG_NAMES.clear();
}}
"#
    ));

    // Host Operation Encoders (`Direct` vs `CommandBuffer`) + Staging Buffers for Regions/Lists!
    if host_encoding == HostEncoding::CommandBuffer {
        out.push_str(
            r#"let __PUI_CMD_BUF = new Int32Array(4096);
let __pui_cmd_len = 0;
let __PUI_CMD_STRS: string[] = [];
function __pui_cmdGrow(need: number): void {
  if (__pui_cmd_len + need <= __PUI_CMD_BUF.length) return;
  const next = new Int32Array(__PUI_CMD_BUF.length * 2 + need);
  next.set(__PUI_CMD_BUF);
  __PUI_CMD_BUF = next;
}
function __pui_create(t: number): number {
  return ui.createNode(t);
}
function __pui_rawInsert(parent: number, child: number, anchor: number): void {
  __pui_treeInsert(parent, child, anchor);
  __pui_cmdGrow(4);
  __PUI_CMD_BUF[__pui_cmd_len++] = 1;
  __PUI_CMD_BUF[__pui_cmd_len++] = parent;
  __PUI_CMD_BUF[__pui_cmd_len++] = child;
  __PUI_CMD_BUF[__pui_cmd_len++] = anchor;
}
function __pui_rawRemove(parent: number, child: number): void {
  __pui_treeRemove(parent, child);
  __pui_cmdGrow(3);
  __PUI_CMD_BUF[__pui_cmd_len++] = 2;
  __PUI_CMD_BUF[__pui_cmd_len++] = parent;
  __PUI_CMD_BUF[__pui_cmd_len++] = child;
}
function __pui_destroy(id: number): void {
  if (__PUI_PARENT[id] === -1) return;
  __pui_treeDestroy(id);
  __pui_cleanupSubtreeMeta(id);
  __pui_cmdGrow(2);
  __PUI_CMD_BUF[__pui_cmd_len++] = 3;
  __PUI_CMD_BUF[__pui_cmd_len++] = id;
}
function __pui_style(id: number, sid: number): void {
  __pui_cmdGrow(3);
  __PUI_CMD_BUF[__pui_cmd_len++] = 4;
  __PUI_CMD_BUF[__pui_cmd_len++] = id;
  __PUI_CMD_BUF[__pui_cmd_len++] = sid;
}
function __pui_prop(id: number, pid: number, val: number): void {
  __pui_cmdGrow(4);
  __PUI_CMD_BUF[__pui_cmd_len++] = 5;
  __PUI_CMD_BUF[__pui_cmd_len++] = id;
  __PUI_CMD_BUF[__pui_cmd_len++] = pid;
  __PUI_CMD_BUF[__pui_cmd_len++] = val | 0;
}
function __pui_text(id: number, txt: string): void {
  const sidx = __PUI_CMD_STRS.length;
  __PUI_CMD_STRS.push(txt);
  __pui_cmdGrow(3);
  __PUI_CMD_BUF[__pui_cmd_len++] = 6;
  __PUI_CMD_BUF[__pui_cmd_len++] = id;
  __PUI_CMD_BUF[__pui_cmd_len++] = sidx;
}
function __pui_image(id: number, tex: number): void {
  __pui_cmdGrow(3);
  __PUI_CMD_BUF[__pui_cmd_len++] = 7;
  __PUI_CMD_BUF[__pui_cmd_len++] = id;
  __PUI_CMD_BUF[__pui_cmd_len++] = tex;
}
function __pui_flushCmdBuf(): void {
  if (__pui_cmd_len === 0) return;
  if (typeof ui.flushCommands === "function") {
    ui.flushCommands(__PUI_CMD_BUF, __pui_cmd_len, __PUI_CMD_STRS);
  } else {
    let p = 0;
    while (p < __pui_cmd_len) {
      const op = __PUI_CMD_BUF[p++];
      if (op === 1) { const pa = __PUI_CMD_BUF[p++], ch = __PUI_CMD_BUF[p++], an = __PUI_CMD_BUF[p++]; ui.insertBefore(pa, ch, an); }
      else if (op === 2) { const pa = __PUI_CMD_BUF[p++], ch = __PUI_CMD_BUF[p++]; ui.removeChild(pa, ch); }
      else if (op === 3) { ui.destroyNode(__PUI_CMD_BUF[p++]); }
      else if (op === 4) { const id = __PUI_CMD_BUF[p++], sid = __PUI_CMD_BUF[p++]; ui.setStyle(id, sid); }
      else if (op === 5) { const id = __PUI_CMD_BUF[p++], pid = __PUI_CMD_BUF[p++], v = __PUI_CMD_BUF[p++]; ui.setProp(id, pid, v); }
      else if (op === 6) { const id = __PUI_CMD_BUF[p++], si = __PUI_CMD_BUF[p++]; ui.setText(id, __PUI_CMD_STRS[si]); }
      else if (op === 7) { const id = __PUI_CMD_BUF[p++], tx = __PUI_CMD_BUF[p++]; ui.setImage(id, tx); }
    }
  }
  __pui_cmd_len = 0;
  __PUI_CMD_STRS.length = 0;
}
"#,
        );
    } else {
        out.push_str(
            r#"function __pui_create(t: number): number { return ui.createNode(t); }
function __pui_rawInsert(parent: number, child: number, anchor: number): void {
  __pui_treeInsert(parent, child, anchor);
  ui.insertBefore(parent, child, anchor);
}
function __pui_rawRemove(parent: number, child: number): void {
  __pui_treeRemove(parent, child);
  ui.removeChild(parent, child);
}
function __pui_destroy(id: number): void {
  if (__PUI_PARENT[id] === -1) return;
  __pui_treeDestroy(id);
  __pui_cleanupSubtreeMeta(id);
  ui.destroyNode(id);
}
function __pui_style(id: number, sid: number): void { ui.setStyle(id, sid); }
function __pui_prop(id: number, pid: number, val: number): void { ui.setProp(id, pid, val); }
function __pui_text(id: number, txt: string): void { ui.setText(id, txt); }
function __pui_image(id: number, tex: number): void { ui.setImage(id, tex); }
"#,
        );
    }

    // Regions (`Show`, `Switch`, `ErrorBoundary`, `Defer`) & Keyed Lists (`For` LIS + `Index`)
    // Disjoint negative slot encoding:
    //   `> 0`               -> host node ID
    //   `-1 .. -499999`     -> child component instance `-cinst`
    //   `-500000 .. -999999`-> branch region `-regId` (`regId >= 500000`)
    //   `<= -1000000`       -> list `-(listId + 1000000)`
    out.push_str(
        r#"const __PUI_STAGING_STACK: number[][] = [];
function __pui_insert(parent: number, child: number, anchor: number): void {
  if (parent < 0) {
    const idx = (-parent) - 1;
    __PUI_STAGING_STACK[idx].push(child);
    return;
  }
  __pui_rawInsert(parent, child, anchor);
}

const __PUI_REGS: any[] = [];
function __pui_allocReg(armCount: number): number {
  const idx = __PUI_REGS.length;
  const insts: number[] = [];
  const nodes: number[][] = [];
  const parents: number[][] = [];
  for (let i = 0; i < armCount; i++) { insts.push(0); nodes.push([]); parents.push([]); }
  __PUI_REGS.push({ active: -1, insts: insts, nodes: nodes, parents: parents, stageIdx: -1 });
  return 500000 + idx;
}
function __pui_regActive(regId: number): number {
  return __PUI_REGS[regId - 500000].active;
}
function __pui_regActiveInst(regId: number): number {
  const r = __PUI_REGS[regId - 500000];
  return r.active >= 0 ? r.insts[r.active] : 0;
}
function __pui_regGetSavedInst(regId: number, arm: number): number {
  return __PUI_REGS[regId - 500000].insts[arm];
}
function __pui_regBeginMount(regId: number, arm: number, binst: number): number {
  const r = __PUI_REGS[regId - 500000];
  r.insts[arm] = binst;
  const sidx = __PUI_STAGING_STACK.length;
  __PUI_STAGING_STACK.push([]);
  r.stageIdx = sidx;
  return -(sidx + 1);
}
function __pui_regCommitMount(regId: number, arm: number, realParent: number, realAnchor: number): void {
  const r = __PUI_REGS[regId - 500000];
  const collected = __PUI_STAGING_STACK[r.stageIdx];
  r.nodes[arm] = collected;
  r.active = arm;
  for (let i = 0; i < collected.length; i++) __pui_insert(realParent, collected[i], realAnchor);
}
function __pui_collectSlotLiveNodes(slotVal: number, out: number[]): void {
  if (slotVal === 0) return;
  if (slotVal > 0) {
    if (__PUI_PARENT[slotVal] > 0 && out.indexOf(slotVal) < 0) {
      let anc = __PUI_PARENT[slotVal];
      while (anc > 1) {
        if (out.indexOf(anc) >= 0) return;
        anc = __PUI_PARENT[anc] || 0;
      }
      out.push(slotVal);
    }
    return;
  }
  if (slotVal <= -1000000) {
    const l = __PUI_LISTS[((-slotVal) - 1000000) - 1];
    if (!l) return;
    for (let i = 0; i < l.nodes.length; i++) {
      const ns = l.nodes[i];
      if (!ns) continue;
      for (let j = 0; j < ns.length; j++) {
        const nid = ns[j];
        if (__PUI_PARENT[nid] > 0 && out.indexOf(nid) < 0) out.push(nid);
      }
    }
    return;
  }
  if (slotVal <= -500000) {
    const cr = __PUI_REGS[(-slotVal) - 500000];
    if (cr && cr.active >= 0 && cr.insts[cr.active] > 0) {
      __pui_collectInstLiveNodes(cr.insts[cr.active], out);
    }
    return;
  }
  __pui_collectInstLiveNodes(-slotVal, out);
}
function __pui_collectInstLiveNodes(binst: number, out: number[]): void {
  if (binst <= 0) return;
  const nb = __PUI_INST_NB[binst], nn = __PUI_INST_NN[binst];
  for (let i = 0; i < nn; i++) __pui_collectSlotLiveNodes(__PUI_NODES[nb + i], out);
}
function __pui_regDeactivate(regId: number, realParent: number, keepAlive: boolean): void {
  const r = __PUI_REGS[regId - 500000];
  if (r.active < 0) return;
  const arm = r.active;
  const live: number[] = [];
  const saved = r.nodes[arm];
  for (let i = 0; i < saved.length; i++) {
    const nid = saved[i];
    if (__PUI_PARENT[nid] > 0 && live.indexOf(nid) < 0) live.push(nid);
  }
  if (r.insts[arm] > 0) __pui_collectInstLiveNodes(r.insts[arm], live);
  if (keepAlive && realParent > 0) {
    const ps: number[] = [];
    for (let i = 0; i < live.length; i++) {
      const p = __PUI_PARENT[live[i]] || realParent;
      ps.push(p);
      if (__PUI_PARENT[live[i]] > 0) __pui_rawRemove(p, live[i]);
    }
    r.nodes[arm] = live;
    r.parents[arm] = ps;
  } else {
    for (let i = 0; i < live.length; i++) __pui_destroy(live[i]);
    r.nodes[arm] = [];
    r.parents[arm] = [];
    r.insts[arm] = 0;
  }
  r.active = -1;
}
function __pui_regReattach(regId: number, arm: number, realParent: number, realAnchor: number): void {
  const r = __PUI_REGS[regId - 500000];
  const ns = r.nodes[arm];
  const ps = r.parents[arm];
  r.active = arm;
  for (let i = 0; i < ns.length; i++) {
    const tp = (ps && ps[i]) ? ps[i] : realParent;
    __pui_insert(tp, ns[i], tp === realParent ? realAnchor : 0);
  }
}
function __pui_regFirstNode(regId: number): number {
  const r = __PUI_REGS[regId - 500000];
  if (!r || r.active < 0) return 0;
  const ns = r.nodes[r.active];
  return ns.length > 0 ? ns[0] : 0;
}

const __PUI_LISTS: any[] = [];
function __pui_allocList(): number {
  const id = __PUI_LISTS.length + 1;
  __PUI_LISTS.push({ keys: [], insts: [], nodes: [], nextKeys: [], nextInsts: [], nextNodes: [], rowStages: [] });
  return id;
}
function __pui_listKeys(lid: number): any[] { return __PUI_LISTS[lid - 1].keys; }
function __pui_listInsts(lid: number): number[] { return __PUI_LISTS[lid - 1].insts; }
function __pui_listPrepareNext(lid: number, n: number): void {
  const l = __PUI_LISTS[lid - 1];
  l.nextKeys = new Array(n);
  l.nextInsts = new Array(n).fill(0);
  l.nextNodes = new Array(n);
  l.rowStages = new Array(n).fill(-1);
}
function __pui_listCopyOldSlot(lid: number, oldIdx: number, newIdx: number, newKey: any): void {
  const l = __PUI_LISTS[lid - 1];
  l.nextKeys[newIdx] = newKey;
  l.nextInsts[newIdx] = l.insts[oldIdx];
  l.nextNodes[newIdx] = l.nodes[oldIdx];
}
function __pui_listBeginRowMount(lid: number, rowPos: number, rinst: number): number {
  const l = __PUI_LISTS[lid - 1];
  l.nextInsts[rowPos] = rinst;
  const sidx = __PUI_STAGING_STACK.length;
  __PUI_STAGING_STACK.push([]);
  l.rowStages[rowPos] = sidx;
  return -(sidx + 1);
}
function __pui_listCommitRowInsert(lid: number, rowPos: number, key: any, realParent: number, realAnchor: number): void {
  const l = __PUI_LISTS[lid - 1];
  const collected = __PUI_STAGING_STACK[l.rowStages[rowPos]];
  l.nextKeys[rowPos] = key;
  l.nextNodes[rowPos] = collected;
  for (let i = 0; i < collected.length; i++) __pui_insert(realParent, collected[i], realAnchor);
}
function __pui_listMoveRow(lid: number, rowPos: number, realParent: number, realAnchor: number): void {
  const ns = __PUI_LISTS[lid - 1].nextNodes[rowPos];
  if (!ns) return;
  for (let i = 0; i < ns.length; i++) __pui_insert(realParent, ns[i], realAnchor);
}
function __pui_listDestroyOldRow(lid: number, oldIdx: number): void {
  const ns = __PUI_LISTS[lid - 1].nodes[oldIdx];
  if (!ns) return;
  for (let i = 0; i < ns.length; i++) __pui_destroy(ns[i]);
}
function __pui_listRowFirstNode(lid: number, rowPos: number): number {
  const l = __PUI_LISTS[lid - 1];
  const ns = l.nextNodes[rowPos] || l.nodes[rowPos];
  return (ns && ns.length > 0) ? ns[0] : 0;
}
function __pui_listFirstNode(lid: number): number {
  const l = __PUI_LISTS[lid - 1];
  if (!l) return 0;
  for (let i = 0; i < l.nodes.length; i++) {
    if (l.nodes[i] && l.nodes[i].length > 0) return l.nodes[i][0];
  }
  return 0;
}
function __pui_listFinishNext(lid: number): void {
  const l = __PUI_LISTS[lid - 1];
  l.keys = l.nextKeys;
  l.insts = l.nextInsts;
  l.nodes = l.nextNodes;
}
function __pui_checkUniqueKeys(keys: any[]): void {
  const seen: any = new Map();
  for (let i = 0; i < keys.length; i++) {
    const k = keys[i];
    const prev = seen.get(k);
    if (prev !== undefined) {
      throw new Error("Duplicate key in <For>: " + String(k) + " at indices " + prev + " and " + i);
    }
    seen.set(k, i);
  }
}
function __pui_computeLisMask(src: Int32Array, n: number): Uint8Array {
  const mask = new Uint8Array(n);
  if (n === 0) return mask;
  const tails = new Int32Array(n);
  const prev = new Int32Array(n).fill(-1);
  let len = 0;
  for (let i = 0; i < n; i++) {
    const v = src[i];
    if (v === 0) continue;
    let lo = 0, hi = len;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (src[tails[mid]] < v) lo = mid + 1;
      else hi = mid;
    }
    if (lo > 0) prev[i] = tails[lo - 1];
    tails[lo] = i;
    if (lo === len) len++;
  }
  if (len > 0) {
    let cur = tails[len - 1];
    while (cur >= 0) { mask[cur] = 1; cur = prev[cur]; }
  }
  return mask;
}
function __pui_ascendToParent(nid: number, expectedParent: number): number {
  let cur = nid;
  while (cur > 1) {
    const p = __PUI_PARENT[cur] || 0;
    if (p <= 0) return 0;
    if (p === expectedParent) return cur;
    cur = p;
  }
  return 0;
}
function __pui_slotFirstNodeInParent(slotVal: number, expectedParent: number): number {
  if (expectedParent <= 0 || slotVal === 0) return 0;
  if (slotVal > 0) return __pui_ascendToParent(slotVal, expectedParent);
  if (slotVal <= -1000000) {
    const l = __PUI_LISTS[((-slotVal) - 1000000) - 1];
    if (!l) return 0;
    for (let i = 0; i < l.nodes.length; i++) {
      const ns = l.nodes[i];
      if (!ns) continue;
      for (let j = 0; j < ns.length; j++) {
        const hit = __pui_ascendToParent(ns[j], expectedParent);
        if (hit > 0) return hit;
      }
    }
    return 0;
  }
  if (slotVal <= -500000) {
    const r = __PUI_REGS[(-slotVal) - 500000];
    if (!r || r.active < 0) return 0;
    if (r.insts[r.active] > 0) {
      const cinst = r.insts[r.active];
      const nb = __PUI_INST_NB[cinst], nn = __PUI_INST_NN[cinst];
      for (let i = 0; i < nn; i++) {
        const hit = __pui_slotFirstNodeInParent(__PUI_NODES[nb + i], expectedParent);
        if (hit > 0) return hit;
      }
    }
    const ns = r.nodes[r.active];
    for (let i = 0; i < ns.length; i++) {
      const hit = __pui_ascendToParent(ns[i], expectedParent);
      if (hit > 0) return hit;
    }
    return 0;
  }
  const cinst = -slotVal;
  const nb = __PUI_INST_NB[cinst], nn = __PUI_INST_NN[cinst];
  for (let i = 0; i < nn; i++) {
    const hit = __pui_slotFirstNodeInParent(__PUI_NODES[nb + i], expectedParent);
    if (hit > 0) return hit;
  }
  return 0;
}

// Ports, Subscriptions, Virtual Clock Timers & Input Dispatch (`pre`, `post`, `deliver`)
let __pui_pending_cmds: any[] = [];
let __pui_next_req_id = 1;
const __pui_inflight_reqs: any = new Map();

function __pui_pushCmd(portId: number, opIdx: number, _cb: number, _l: number, _rkn: number, _rks: string, _rh: number, args: any[]): void {
  __pui_pending_cmds.push({ isReq: false, portId: portId, opIdx: opIdx, cbId: -1, lens: 0, rkn: 0, rks: "", rh: -1, args: args });
}
function __pui_pushReq(portId: number, opIdx: number, cbId: number, lens: number, rkn: number, rks: string, rh: number, args: any[]): void {
  __pui_pending_cmds.push({ isReq: true, portId: portId, opIdx: opIdx, cbId: cbId, lens: lens, rkn: rkn, rks: rks, rh: rh, args: args });
}

let __pui_cur_tick = 0;
let __pui_prev_buttons = 0;
let __pui_sub_gen = 0;
const __pui_active_subs: any = new Map();

function __pui_tickHz(): number {
  return (ui && ui.__tickHz > 0) ? ui.__tickHz : 60;
}
function __pui_nowMs(): number {
  return (__pui_cur_tick * 1000) / __pui_tickHz();
}
function __pui_subBeginPass(): void {
  __pui_sub_gen++;
}
function __pui_subTimer(siteId: number, key: string, periodic: number, ms: number, restartTok: string, hid: number, cinst: number): void {
  const id = siteId + ":" + key;
  const ex = __pui_active_subs.get(id);
  const dur = ms > 0 ? ms : 1;
  if (ex && ex.kind === "timer" && ex.periodic === periodic && ex.ms === dur && ex.restartTok === restartTok) {
    ex.gen = __pui_sub_gen;
    ex.hid = hid;
    ex.cinst = cinst;
    return;
  }
  __pui_active_subs.set(id, {
    kind: "timer",
    gen: __pui_sub_gen,
    periodic: periodic,
    ms: dur,
    restartTok: restartTok,
    dueMs: __pui_nowMs() + dur,
    fired: false,
    hid: hid,
    cinst: cinst,
  });
}
function __pui_subFrame(siteId: number, key: string, hid: number, cinst: number): void {
  const id = siteId + ":" + key;
  __pui_active_subs.set(id, { kind: "frame", gen: __pui_sub_gen, hid: hid, cinst: cinst });
}
function __pui_subButton(siteId: number, key: string, btnName: string, mode: string, hid: number, cinst: number): void {
  const id = siteId + ":" + key;
  __pui_active_subs.set(id, { kind: "button", gen: __pui_sub_gen, btn: btnName, mode: mode, hid: hid, cinst: cinst });
}
function __pui_subStream(siteId: number, key: string, portId: number, opIdx: number, hid: number, cinst: number): void {
  const id = siteId + ":" + key;
  const ex = __pui_active_subs.get(id);
  if (ex && ex.kind === "stream") {
    ex.gen = __pui_sub_gen;
    ex.hid = hid;
    ex.cinst = cinst;
    return;
  }
  const entry: any = { kind: "stream", gen: __pui_sub_gen, portId: portId, opIdx: opIdx, hid: hid, cinst: cinst, streamObj: null };
  const cap = __PUI_PORT_CAPS[portId];
  const op = __PUI_PORT_OPS[portId][opIdx];
  const ports = ui && ui.__pui_ports;
  if (ports && ports[cap] && ports[cap][op]) {
    const sobj = ports[cap][op];
    entry.streamObj = sobj;
    if (typeof sobj.start === "function") {
      sobj.start((ev0: any, ev1: any) => {
        __pui_invokeHandler(entry.hid, entry.cinst, ev0, ev1);
      });
    }
  }
  __pui_active_subs.set(id, entry);
}
function __pui_subTask(siteId: number, key: string, portId: number, opIdx: number, args: any[], restartTok: string, hid: number, cinst: number): void {
  const id = siteId + ":" + key;
  const ex = __pui_active_subs.get(id);
  if (ex && ex.kind === "task" && ex.restartTok === restartTok) {
    ex.gen = __pui_sub_gen;
    ex.hid = hid;
    ex.cinst = cinst;
    return;
  }
  if (ex && ex.reqId) __pui_inflight_reqs.delete(ex.reqId);
  const reqId = __pui_next_req_id++;
  const entry: any = { kind: "task", gen: __pui_sub_gen, restartTok: restartTok, reqId: reqId, hid: hid, cinst: cinst };
  __pui_inflight_reqs.set(reqId, { isSubTask: true, subEntry: entry });
  __pui_pending_cmds.push({ isReq: true, preAssignedReqId: reqId, portId: portId, opIdx: opIdx, args: args });
  __pui_active_subs.set(id, entry);
}
function __pui_subEndPass(): void {
  const toDelete: string[] = [];
  __pui_active_subs.forEach((v: any, k: string) => {
    if (v.gen !== __pui_sub_gen) {
      if (v.kind === "stream" && v.streamObj && typeof v.streamObj.stop === "function") v.streamObj.stop();
      if (v.kind === "task" && v.reqId) __pui_inflight_reqs.delete(v.reqId);
      toDelete.push(k);
    }
  });
  for (let i = 0; i < toDelete.length; i++) __pui_active_subs.delete(toDelete[i]);
}

function __pui_buttonMaskForName(name: string): number {
  if (ui && ui.__buttonBits && typeof ui.__buttonBits[name] === "number") return ui.__buttonBits[name];
  if (name === "A") return 1;
  if (name === "B") return 2;
  if (name === "C" || name === "Select") return 4;
  if (name === "Start") return 8;
  if (name === "Up") return 16;
  if (name === "Down") return 32;
  if (name === "Left") return 64;
  if (name === "Right") return 128;
  if (name === "Back") return 256;
  return 0;
}

function __pui_findHitAncestor(startNode: number, evKind: number): number {
  let cur = startNode;
  let guard = 0;
  while (cur > 0 && guard < 128) {
    const rec = __PUI_HITS[cur];
    if (rec && rec[evKind]) return cur;
    cur = __PUI_PARENT[cur] || 0;
    guard++;
  }
  return 0;
}

let __pui_touch_down_target = 0;
let __pui_ckpt_needed = 0;

function __pui_pre(tick: number, buttons: number, touches: any, hits: any): number {
  __pui_cur_tick = tick;
  const now = __pui_nowMs();

  // 1. Button edges
  const btn = buttons | 0;
  const pressed = btn & (~__pui_prev_buttons);
  const released = (~btn) & __pui_prev_buttons;
  __pui_prev_buttons = btn;

  // 2. Subscriptions: timers, per-frame, buttons
  __pui_active_subs.forEach((v: any) => {
    if (v.kind === "frame") {
      __pui_invokeHandler(v.hid, v.cinst, now, 0);
    } else if (v.kind === "timer" && !v.fired && now >= v.dueMs) {
      __pui_invokeHandler(v.hid, v.cinst, now, 0);
      if (v.periodic !== 0) {
        while (v.dueMs <= now) v.dueMs += v.ms;
      } else {
        v.fired = true;
      }
    } else if (v.kind === "button") {
      const bit = __pui_buttonMaskForName(v.btn);
      if (bit !== 0) {
        if ((v.mode === "press" && (pressed & bit) !== 0) ||
            ((v.mode === "release" || v.mode === "click") && (released & bit) !== 0) ||
            (v.mode === "hold" && (btn & bit) !== 0)) {
          __pui_invokeHandler(v.hid, v.cinst, now, 0);
        }
      }
    }
  });

  // 3. Touch / hit dispatch (`protocol.md` Section 2: `touches` Uint32Array, `hits` Int32Array)
  if (touches && hits && touches.length > 0 && hits.length > 0) {
    const word = touches[0] >>> 0;
    const cancelled = (word & 0x40000000) !== 0;
    const phase = (word >>> 28) & 3; // 0/1 down, 2 move, 3 up (or simple hit trigger when phase === 0 && hit > 0)
    const hitNode = hits[0] | 0;
    if (cancelled) {
      if (__pui_touch_down_target > 0 && typeof ui.setActive === "function") ui.setActive(__pui_touch_down_target, 0);
      __pui_touch_down_target = 0;
    } else if (hitNode > 0 && (phase === 0 || phase === 1)) {
      const target = __pui_findHitAncestor(hitNode, 1);
      if (target > 0) {
        __pui_touch_down_target = target;
        if (typeof ui.setActive === "function") ui.setActive(target, 1);
        if (phase === 0) {
          const pair = __PUI_HITS[target][1];
          __pui_invokeHandler(pair[0], pair[1], 0, 0);
          if (typeof ui.setActive === "function") ui.setActive(target, 0);
          __pui_touch_down_target = 0;
        }
      }
    } else if (phase === 3 && __pui_touch_down_target > 0) {
      const target = __pui_touch_down_target;
      __pui_touch_down_target = 0;
      if (typeof ui.setActive === "function") ui.setActive(target, 0);
      if (__PUI_HITS[target] && __PUI_HITS[target][1]) {
        const pair = __PUI_HITS[target][1];
        __pui_invokeHandler(pair[0], pair[1], 0, 0);
      }
    }
  }

  let flags = 0;
  if (__pui_q_count > 0) flags = flags | 1 | 2;
  if (__pui_local_dirty !== 0 || __pui_defer_pending !== 0) {
    flags = flags | 2;
    __pui_defer_pending = 0;
  }
  if (__pui_ckpt_needed !== 0) {
    flags = flags | 4;
    __pui_ckpt_needed = 0;
  }
  return flags;
}

function __pui_post(): number {
  const cmds = __pui_pending_cmds;
  __pui_pending_cmds = [];
  const ports = ui && ui.__pui_ports;
  for (let i = 0; i < cmds.length; i++) {
    const c = cmds[i];
    const cap = __PUI_PORT_CAPS[c.portId];
    const op = __PUI_PORT_OPS[c.portId][c.opIdx];
    const impl = ports && ports[cap];
    if (!impl || typeof impl[op] !== "function") continue;
    if (!c.isReq) {
      impl[op](...c.args);
    } else {
      const reqId = c.preAssignedReqId ? c.preAssignedReqId : (__pui_next_req_id++);
      if (!c.preAssignedReqId) {
        __pui_inflight_reqs.set(reqId, { isSubTask: false, cbId: c.cbId, lens: c.lens, rkn: c.rkn, rks: c.rks, rh: c.rh });
      }
      try {
        impl[op](reqId, ...c.args);
      } catch (err: any) {
        __pui_deliver(reqId, false, String(err && err.message ? err.message : err));
      }
    }
  }

  if (__pui_q_count > 0 || __pui_defer_pending !== 0) return __pui_cur_tick + 1;
  let nextDueMs = Infinity;
  let hasFrame = false;
  __pui_active_subs.forEach((v: any) => {
    if (v.kind === "frame") hasFrame = true;
    else if (v.kind === "timer" && !v.fired && v.dueMs < nextDueMs) nextDueMs = v.dueMs;
  });
  if (hasFrame) return __pui_cur_tick + 1;
  if (nextDueMs < Infinity) {
    const wakeTick = Math.ceil((nextDueMs * __pui_tickHz()) / 1000);
    return wakeTick > __pui_cur_tick ? wakeTick : (__pui_cur_tick + 1);
  }
  return -1;
}

function __pui_deliver(reqId: number, ok: boolean, value: any): void {
  const rec = __pui_inflight_reqs.get(reqId);
  if (!rec) return;
  __pui_inflight_reqs.delete(reqId);
  if (rec.isSubTask) {
    const se = rec.subEntry;
    __pui_invokeHandler(se.hid, se.cinst, { ok: Boolean(ok), value: ok ? value : null, error: ok ? "" : String(value) }, ok ? 1 : 0);
  } else {
    __pui_deliver_cb(rec.cbId, rec.lens, rec.rkn, rec.rks, rec.rh, Boolean(ok), value);
  }
}

// Semantic test & devtools helpers installed on `ui.__pui_driver` for headless test hosts (`mountTest`)
if (ui) {
  ui.__pui_driver = {
    fireEvent(nodeId: number, evKind: number, ev0: any, ev1: any): boolean {
      const target = __pui_findHitAncestor(nodeId, evKind);
      if (target <= 0) return false;
      const pair = __PUI_HITS[target][evKind];
      __pui_invokeHandler(pair[0], pair[1], ev0, ev1);
      return true;
    },
    debugNameOf(nodeId: number): string {
      return __PUI_DEBUG_NAMES.get(nodeId) || "";
    },
    findNodeByDebugName(name: string): number {
      const stack: number[] = [1];
      while (stack.length > 0) {
        const cur = stack.pop()!;
        if (__PUI_DEBUG_NAMES.get(cur) === name) return cur;
        const kids = __PUI_CHILDREN[cur];
        if (kids) {
          for (let i = kids.length - 1; i >= 0; i--) stack.push(kids[i]);
        }
      }
      return 0;
    },
    findAllByDebugName(name: string): number[] {
      const out: number[] = [];
      const stack: number[] = [1];
      while (stack.length > 0) {
        const cur = stack.pop()!;
        if (__PUI_DEBUG_NAMES.get(cur) === name) out.push(cur);
        const kids = __PUI_CHILDREN[cur];
        if (kids) {
          for (let i = kids.length - 1; i >= 0; i--) stack.push(kids[i]);
        }
      }
      return out;
    },
  };
}
"#,
    );
}

fn emit_protocol_mount_footer(
    out: &mut String,
    prog: &LinkedProgram,
    layout: &ModelLayout,
    extra_obligations: &mut Vec<(String, ModuleId, Span, bool)>,
) {
    let Some(ref app) = prog.app else {
        return;
    };
    let Some(ref root_ty) = layout.root_type else {
        return;
    };

    let root_ts = root_ty.ts_type_str(&layout.structs);
    let root_slug = root_ty.codec_slug(&layout.structs);

    let init_fn_name = match app.init_sym {
        ResolvedSymbol::Helper(hid) => prog.helpers[hid].mangled_name.clone(),
        _ => "init".to_owned(),
    };
    let on_error_call = match app.on_error_sym {
        Some(ResolvedSymbol::Helper(hid)) => {
            format!("{}(String(err));", prog.helpers[hid].mangled_name)
        }
        _ => String::new(),
    };

    out.push_str(&format!(
        "function __pui_reportError(err: any): void {{ {on_error_call} }}\n"
    ));

    // Pure-borrowing `encode(m)` and `decode(text)`
    let encode_body =
        crate::engine::compiler::ui::model::inline_encode_expr("m", root_ty, &layout.structs);
    let decode_body = if root_ty.is_scalar_or_string() {
        format!("JSON.parse(text) as {root_ts}")
    } else {
        format!("__pui_dec_{root_slug}(text)")
    };

    out.push_str(&format!(
        "function __pui_encode(m: {root_ts}): string {{\n  if (m === null) return \"\";\n  return {encode_body};\n}}\nfunction __pui_decode(text: string): {root_ts} {{\n  return {decode_body};\n}}\n"
    ));

    // Checkpoint & Recover (saving both the encoded linear root AND any numeric workspace `buffer(...)`s!)
    let mut save_bufs = String::new();
    let mut restore_bufs = String::new();
    for (bi, buf) in prog.buffers.iter().enumerate() {
        save_bufs.push_str(&format!(
            "  __pui_ckpt_bufs[{bi}] = {}.slice();\n",
            buf.mangled_name
        ));
        restore_bufs.push_str(&format!(
            "  if (__pui_ckpt_bufs[{bi}]) {}.set(__pui_ckpt_bufs[{bi}]);\n",
            buf.mangled_name
        ));
    }

    out.push_str(&format!(
        "let __pui_ckpt_json = \"\";\nconst __pui_ckpt_bufs: any[] = [];\nfunction __pui_checkpoint(m: {root_ts}): void {{\n  if (m === null) return;\n  __pui_ckpt_json = __pui_encode(m);\n{save_bufs}}}\nfunction __pui_recover(message: string): {root_ts} {{\n  __pui_pending_cmds.length = 0;\n  __pui_q_clear();\n{restore_bufs}  __pui_markAllDirty();\n  __pui_reportError(message);\n  if (__pui_ckpt_json.length > 0) return __pui_decode(__pui_ckpt_json);\n  return {init_fn_name}();\n}}\n"
    ));

    if root_ty.is_non_scalar_heap() {
        extra_obligations.push(("__pui_encode".to_owned(), app.module_id, app.span, false));
        extra_obligations.push((
            "__pui_checkpoint".to_owned(),
            app.module_id,
            app.span,
            false,
        ));
    }

    out.push_str(&format!(
        "if (ui && typeof ui.__pui_mount === \"function\") {{\n  ui.__pui_mount({{\n    version: 1,\n    schema: {},\n    init: {init_fn_name},\n    pre: __pui_pre,\n    step: __pui_step,\n    view: __pui_view_entry,\n    checkpoint: __pui_checkpoint,\n    post: __pui_post,\n    recover: __pui_recover,\n    deliver: __pui_deliver,\n    encode: __pui_encode,\n    decode: __pui_decode,\n  }});\n}}\n",
        quote_js_str(&layout.schema_hash)
    ));
}

#[derive(Clone, Debug)]
struct ParsedPerceusReport {
    unique: bool,
    borrow_mask: u32,
}

fn parse_perceus_reports(diags: &[String]) -> BTreeMap<String, ParsedPerceusReport> {
    let mut map = BTreeMap::new();
    for line in diags {
        if !line.starts_with("perceus-report:") {
            continue;
        }
        let Some(fn_pos) = line.find(": fn ") else {
            continue;
        };
        let after_fn = &line[fn_pos + 5..];
        let Some(pipe_pos) = after_fn.find(" | ") else {
            continue;
        };
        let fn_name = after_fn[..pipe_pos].trim().to_owned();
        let rest = &after_fn[pipe_pos + 3..];
        let unique = rest.starts_with("unique=true");
        let borrow_mask = rest
            .find("borrow=0x")
            .and_then(|bp| {
                let hex_tail = &rest[bp + 9..];
                let end = hex_tail
                    .find(|c: char| !c.is_ascii_hexdigit())
                    .unwrap_or(hex_tail.len());
                u32::from_str_radix(&hex_tail[..end], 16).ok()
            })
            .unwrap_or(0);
        map.insert(
            fn_name,
            ParsedPerceusReport {
                unique,
                borrow_mask,
            },
        );
    }
    map
}

fn parse_perceus_warnings(diags: &[String]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in diags {
        if !line.starts_with("perceus-warn:") {
            continue;
        }
        if let Some(fn_pos) = line.find(": fn ") {
            let after_fn = &line[fn_pos + 5..];
            if let Some(colon) = after_fn.find(": ") {
                let fn_name = after_fn[..colon].trim().to_owned();
                let msg = after_fn[colon + 2..].trim().to_owned();
                map.entry(fn_name).or_insert(msg);
            }
        }
    }
    map
}

fn build_app_manifest_json(
    schema_hash: &str,
    required_capabilities: &[String],
    tx_out: &CompiledTransactions,
) -> String {
    let mut out = String::from("{\"protocolVersion\":1,\"schema\":\"");
    push_json_escaped(&mut out, schema_hash);
    out.push_str("\",\"capabilities\":[");
    for (i, cap) in required_capabilities.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        push_json_escaped(&mut out, cap);
        out.push('"');
    }
    out.push_str("],\"transactions\":[");
    for (i, tx) in tx_out.txs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        out.push_str(&tx.tx_id.to_string());
        out.push_str(",\"name\":\"");
        push_json_escaped(&mut out, &tx.name);
        out.push_str("\"}");
    }
    out.push_str("]}");
    out
}

fn build_report_struct(
    layout: &ModelLayout,
    dirty: &DirtyAllocation,
    tx_out: &CompiledTransactions,
    view_out: &CompiledViews,
    oxc_bytes: usize,
    styles_bytes: usize,
    perceus_qualified_functions: usize,
) -> UiBuildReport {
    let transactions = tx_out
        .txs
        .iter()
        .map(|t| TxReportEntry {
            tx_id: t.tx_id,
            name: t.name.clone(),
            shapes_emitted: t.shapes_emitted.clone(),
            write_paths: t.write_paths.clone(),
            flat_arg_slots: t.flat_params.len(),
        })
        .collect();

    let dirty_domains = dirty
        .domains
        .iter()
        .map(|d| DirtyDomainReport {
            domain_id: d.domain_id,
            domain_name: d.domain_name.clone(),
            class_count: d.classes.len(),
            word_count: d.word_count,
            classes: d
                .classes
                .iter()
                .map(|c| DirtyClassReport {
                    bit_index: c.bit_index,
                    paths: c.paths.iter().map(ModelPath::display_name).collect(),
                    reader_count: c.reader_count,
                })
                .collect(),
        })
        .collect();

    UiBuildReport {
        schema_hash: layout.schema_hash.clone(),
        transactions,
        copying_array_ops: tx_out.copying_array_ops.clone(),
        split_functions: tx_out.split_functions.clone(),
        dirty_domains,
        merged_dirty_classes: dirty.merged_classes.clone(),
        components: view_out.component_reports.clone(),
        style_count: view_out.styles.entries.len(),
        subscription_sites: view_out.subscription_sites,
        required_capabilities: view_out.required_capabilities.iter().cloned().collect(),
        oxc_bytes,
        styles_bytes,
        perceus_qualified_functions,
    }
}
