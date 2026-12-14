//! Build Report and Inspect Report structures and deterministic JSON/text formatters
//! (`docs/perceus-ui/implementation.md#28-ownership-check`,
//! `docs/perceus-ui/quality-and-tooling.md#3-the-build-report`).

use crate::engine::compiler::ui::diag::push_json_escaped;
use crate::engine::compiler::ui::dirty::MergedDirtyClass;

/// Record of an array operation inside a transaction that falls back to copying rather than `E4` in-place reuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyingArrayOpRecord {
    pub tx_name: String,
    pub operation: String,
    pub file: String,
    pub line: u32,
    pub col: u32,
}

/// Record of an oversized function automatically split at statement or region boundaries (`C3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitFunctionRecord {
    pub original_name: String,
    pub part_count: usize,
    pub reason: String,
}

/// Record of a `share(...)` or `pack<T>(...)` boundary crossing (`D18`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossingReportEntry {
    pub kind: String,
    pub context: String,
    pub file: String,
    pub line: u32,
    pub col: u32,
}

/// Record of a direct call to an ordinary module (external package or legacy `*.plain.ts`) with its dependent model paths (`D18`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrdinaryCallReportEntry {
    pub callee: String,
    pub module: String,
    pub dependent_paths: Vec<String>,
    pub file: String,
    pub line: u32,
    pub col: u32,
}

/// Per-transaction entry in the Build Report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxReportEntry {
    pub tx_id: u16,
    pub name: String,
    pub shapes_emitted: Vec<String>,
    pub write_paths: Vec<String>,
    pub flat_arg_slots: usize,
}

/// One read-equivalence class in a mask domain report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyClassReport {
    pub bit_index: usize,
    pub paths: Vec<String>,
    pub reader_count: usize,
}

/// Per-mask-domain entry in the Build Report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyDomainReport {
    pub domain_id: usize,
    pub domain_name: String,
    pub class_count: usize,
    pub word_count: usize,
    pub classes: Vec<DirtyClassReport>,
}

/// Per-component static slot footprint and subtree dirty mask in the Build Report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentSlotReport {
    pub name: String,
    pub node_slots: usize,
    pub num_slots: usize,
    pub cap_num_slots: usize,
    pub cap_str_slots: usize,
    pub loc_num_slots: usize,
    pub loc_str_slots: usize,
    pub val_slots: usize,
    pub subtree_dirty_words: Vec<u32>,
}

/// Complete machine-readable and human-readable Build Report produced by `qjsc ui build --report`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiBuildReport {
    pub schema_hash: String,
    pub backend: String,
    pub strict: bool,
    pub finding_count: usize,
    pub transactions: Vec<TxReportEntry>,
    pub copying_array_ops: Vec<CopyingArrayOpRecord>,
    pub share_pack_crossings: Vec<CrossingReportEntry>,
    pub ordinary_calls: Vec<OrdinaryCallReportEntry>,
    pub split_functions: Vec<SplitFunctionRecord>,
    pub dirty_domains: Vec<DirtyDomainReport>,
    pub merged_dirty_classes: Vec<MergedDirtyClass>,
    pub components: Vec<ComponentSlotReport>,
    pub style_count: usize,
    pub subscription_sites: usize,
    pub required_capabilities: Vec<String>,
    pub oxc_bytes: usize,
    pub styles_bytes: usize,
    pub perceus_qualified_functions: usize,
}

impl UiBuildReport {
    /// Deterministic JSON representation of the Build Report.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(1280);
        out.push_str("{\"schema\":\"");
        push_json_escaped(&mut out, &self.schema_hash);
        out.push_str("\",\"backend\":\"");
        push_json_escaped(&mut out, &self.backend);
        out.push_str("\",\"strict\":");
        out.push_str(if self.strict { "true" } else { "false" });
        out.push_str(",\"findingCount\":");
        out.push_str(&self.finding_count.to_string());
        out.push_str(",\"oxcBytes\":");
        out.push_str(&self.oxc_bytes.to_string());
        out.push_str(",\"stylesBytes\":");
        out.push_str(&self.styles_bytes.to_string());
        out.push_str(",\"styleCount\":");
        out.push_str(&self.style_count.to_string());
        out.push_str(",\"subscriptionSites\":");
        out.push_str(&self.subscription_sites.to_string());
        out.push_str(",\"perceusQualifiedFunctions\":");
        out.push_str(&self.perceus_qualified_functions.to_string());

        out.push_str(",\"requiredCapabilities\":[");
        for (i, cap) in self.required_capabilities.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('"');
            push_json_escaped(&mut out, cap);
            out.push('"');
        }
        out.push(']');

        out.push_str(",\"transactions\":[");
        for (i, tx) in self.transactions.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"txId\":");
            out.push_str(&tx.tx_id.to_string());
            out.push_str(",\"name\":\"");
            push_json_escaped(&mut out, &tx.name);
            out.push_str("\",\"flatArgSlots\":");
            out.push_str(&tx.flat_arg_slots.to_string());
            out.push_str(",\"shapes\":[");
            for (j, sh) in tx.shapes_emitted.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push('"');
                push_json_escaped(&mut out, sh);
                out.push('"');
            }
            out.push_str("],\"writePaths\":[");
            for (j, wp) in tx.write_paths.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push('"');
                push_json_escaped(&mut out, wp);
                out.push('"');
            }
            out.push_str("]}");
        }
        out.push(']');

        out.push_str(",\"copyingArrayOps\":[");
        for (i, op) in self.copying_array_ops.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"tx\":\"");
            push_json_escaped(&mut out, &op.tx_name);
            out.push_str("\",\"operation\":\"");
            push_json_escaped(&mut out, &op.operation);
            out.push_str("\",\"file\":\"");
            push_json_escaped(&mut out, &op.file);
            out.push_str("\",\"line\":");
            out.push_str(&op.line.to_string());
            out.push_str(",\"col\":");
            out.push_str(&op.col.to_string());
            out.push('}');
        }
        out.push(']');

        out.push_str(",\"sharePackCrossings\":[");
        for (i, cr) in self.share_pack_crossings.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"kind\":\"");
            push_json_escaped(&mut out, &cr.kind);
            out.push_str("\",\"context\":\"");
            push_json_escaped(&mut out, &cr.context);
            out.push_str("\",\"file\":\"");
            push_json_escaped(&mut out, &cr.file);
            out.push_str("\",\"line\":");
            out.push_str(&cr.line.to_string());
            out.push_str(",\"col\":");
            out.push_str(&cr.col.to_string());
            out.push('}');
        }
        out.push(']');

        out.push_str(",\"ordinaryCalls\":[");
        for (i, oc) in self.ordinary_calls.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"callee\":\"");
            push_json_escaped(&mut out, &oc.callee);
            out.push_str("\",\"module\":\"");
            push_json_escaped(&mut out, &oc.module);
            out.push_str("\",\"dependentPaths\":[");
            for (j, dp) in oc.dependent_paths.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push('"');
                push_json_escaped(&mut out, dp);
                out.push('"');
            }
            out.push_str("],\"file\":\"");
            push_json_escaped(&mut out, &oc.file);
            out.push_str("\",\"line\":");
            out.push_str(&oc.line.to_string());
            out.push_str(",\"col\":");
            out.push_str(&oc.col.to_string());
            out.push('}');
        }
        out.push(']');

        out.push_str(",\"splitFunctions\":[");
        for (i, sf) in self.split_functions.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":\"");
            push_json_escaped(&mut out, &sf.original_name);
            out.push_str("\",\"parts\":");
            out.push_str(&sf.part_count.to_string());
            out.push_str(",\"reason\":\"");
            push_json_escaped(&mut out, &sf.reason);
            out.push_str("\"}");
        }
        out.push(']');

        out.push_str(",\"dirtyDomains\":[");
        for (i, dom) in self.dirty_domains.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"domainId\":");
            out.push_str(&dom.domain_id.to_string());
            out.push_str(",\"name\":\"");
            push_json_escaped(&mut out, &dom.domain_name);
            out.push_str("\",\"classCount\":");
            out.push_str(&dom.class_count.to_string());
            out.push_str(",\"wordCount\":");
            out.push_str(&dom.word_count.to_string());
            out.push_str(",\"classes\":[");
            for (j, cl) in dom.classes.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str("{\"bit\":");
                out.push_str(&cl.bit_index.to_string());
                out.push_str(",\"readerCount\":");
                out.push_str(&cl.reader_count.to_string());
                out.push_str(",\"paths\":[");
                for (k, p) in cl.paths.iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    out.push('"');
                    push_json_escaped(&mut out, p);
                    out.push('"');
                }
                out.push_str("]}");
            }
            out.push_str("]}");
        }
        out.push(']');

        out.push_str(",\"mergedDirtyClasses\":[");
        for (i, mc) in self.merged_dirty_classes.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"domain\":\"");
            push_json_escaped(&mut out, &mc.domain_name);
            out.push_str("\",\"into\":\"");
            push_json_escaped(&mut out, &mc.into_path);
            out.push_str("\",\"readerCount\":");
            out.push_str(&mc.reader_count.to_string());
            out.push_str(",\"mergedPaths\":[");
            for (j, mp) in mc.merged_paths.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push('"');
                push_json_escaped(&mut out, mp);
                out.push('"');
            }
            out.push_str("]}");
        }
        out.push(']');

        out.push_str(",\"components\":[");
        for (i, comp) in self.components.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":\"");
            push_json_escaped(&mut out, &comp.name);
            out.push_str("\",\"nodeSlots\":");
            out.push_str(&comp.node_slots.to_string());
            out.push_str(",\"numSlots\":");
            out.push_str(&comp.num_slots.to_string());
            out.push_str(",\"capNumSlots\":");
            out.push_str(&comp.cap_num_slots.to_string());
            out.push_str(",\"capStrSlots\":");
            out.push_str(&comp.cap_str_slots.to_string());
            out.push_str(",\"locNumSlots\":");
            out.push_str(&comp.loc_num_slots.to_string());
            out.push_str(",\"locStrSlots\":");
            out.push_str(&comp.loc_str_slots.to_string());
            out.push_str(",\"valSlots\":");
            out.push_str(&comp.val_slots.to_string());
            out.push_str(",\"subtreeDirtyWords\":[");
            for (j, w) in comp.subtree_dirty_words.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&w.to_string());
            }
            out.push_str("]}");
        }
        out.push_str("]}");
        out
    }

    /// Concise human-readable text rendering of the Build Report.
    #[must_use]
    pub fn to_human_string(&self) -> String {
        let mut out = String::with_capacity(640);
        out.push_str(&format!(
            "Perceus-UI Build Report (schema {}, backend={}, strict={}, findings={})\n",
            self.schema_hash, self.backend, self.strict, self.finding_count
        ));
        out.push_str(&format!(
            "  Artifacts: .oxc = {} B, styles.bin = {} B ({} styles)\n",
            self.oxc_bytes, self.styles_bytes, self.style_count
        ));
        out.push_str(&format!(
            "  Perceus-qualified functions: {}, Subscription sites: {}\n",
            self.perceus_qualified_functions, self.subscription_sites
        ));
        if !self.required_capabilities.is_empty() {
            out.push_str(&format!(
                "  Required capabilities: {}\n",
                self.required_capabilities.join(", ")
            ));
        }
        out.push_str(&format!("  Transactions ({}):\n", self.transactions.len()));
        for tx in &self.transactions {
            out.push_str(&format!(
                "    [{}] {} (args={}, shapes=[{}], writes=[{}])\n",
                tx.tx_id,
                tx.name,
                tx.flat_arg_slots,
                tx.shapes_emitted.join(", "),
                tx.write_paths.join(", ")
            ));
        }
        if !self.copying_array_ops.is_empty() {
            out.push_str("  Copying array ops:\n");
            for op in &self.copying_array_ops {
                out.push_str(&format!(
                    "    {}: {} at {}:{}:{}\n",
                    op.tx_name, op.operation, op.file, op.line, op.col
                ));
            }
        }
        if !self.share_pack_crossings.is_empty() {
            out.push_str("  share/pack crossings:\n");
            for cr in &self.share_pack_crossings {
                out.push_str(&format!(
                    "    {} ({}) at {}:{}:{}\n",
                    cr.kind, cr.context, cr.file, cr.line, cr.col
                ));
            }
        }
        if !self.ordinary_calls.is_empty() {
            out.push_str("  Ordinary JS calls:\n");
            for oc in &self.ordinary_calls {
                out.push_str(&format!(
                    "    {} [{}] depends on [{}] at {}:{}:{}\n",
                    oc.callee,
                    oc.module,
                    oc.dependent_paths.join(", "),
                    oc.file,
                    oc.line,
                    oc.col
                ));
            }
        }
        if !self.split_functions.is_empty() {
            out.push_str("  Split functions:\n");
            for sf in &self.split_functions {
                out.push_str(&format!(
                    "    {} -> {} parts ({})\n",
                    sf.original_name, sf.part_count, sf.reason
                ));
            }
        }
        out.push_str(&format!(
            "  Dirty domains ({}):\n",
            self.dirty_domains.len()
        ));
        for dom in &self.dirty_domains {
            out.push_str(&format!(
                "    domain {} ({}): {} class(es) in {} word(s)\n",
                dom.domain_id, dom.domain_name, dom.class_count, dom.word_count
            ));
        }
        if !self.merged_dirty_classes.is_empty() {
            out.push_str("  Merged dirty classes:\n");
            for mc in &self.merged_dirty_classes {
                out.push_str(&format!(
                    "    {}: [{}] -> {} ({} readers)\n",
                    mc.domain_name,
                    mc.merged_paths.join(", "),
                    mc.into_path,
                    mc.reader_count
                ));
            }
        }
        out.push_str(&format!("  Components ({}):\n", self.components.len()));
        for c in &self.components {
            out.push_str(&format!(
                "    {}: nodes={}, nums={}, cap=({}n,{}s), local=({}n,{}s), vals={}\n",
                c.name,
                c.node_slots,
                c.num_slots,
                c.cap_num_slots,
                c.cap_str_slots,
                c.loc_num_slots,
                c.loc_str_slots,
                c.val_slots
            ));
        }
        out
    }
}

/// Inspection summary returned by `inspect_ui_products` (`qjsc ui inspect`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiInspectReport {
    pub schema_hash: String,
    pub oxc_bytes: usize,
    pub oxc_valid: bool,
    pub styles_bytes: usize,
    pub styles_json_valid: bool,
    pub styles_json_version: u32,
    pub style_record_count: u32,
    pub required_capabilities: Vec<String>,
    pub transaction_count: usize,
    pub component_count: usize,
}

impl UiInspectReport {
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(256);
        out.push_str("{\"schema\":\"");
        push_json_escaped(&mut out, &self.schema_hash);
        out.push_str("\",\"oxcBytes\":");
        out.push_str(&self.oxc_bytes.to_string());
        out.push_str(",\"oxcValid\":");
        out.push_str(if self.oxc_valid { "true" } else { "false" });
        out.push_str(",\"stylesBytes\":");
        out.push_str(&self.styles_bytes.to_string());
        out.push_str(",\"stylesJsonValid\":");
        out.push_str(if self.styles_json_valid {
            "true"
        } else {
            "false"
        });
        out.push_str(",\"stylesJsonVersion\":");
        out.push_str(&self.styles_json_version.to_string());
        out.push_str(",\"styleRecordCount\":");
        out.push_str(&self.style_record_count.to_string());
        out.push_str(",\"transactionCount\":");
        out.push_str(&self.transaction_count.to_string());
        out.push_str(",\"componentCount\":");
        out.push_str(&self.component_count.to_string());
        out.push_str(",\"requiredCapabilities\":[");
        for (i, cap) in self.required_capabilities.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('"');
            push_json_escaped(&mut out, cap);
            out.push('"');
        }
        out.push_str("]}");
        out
    }

    #[must_use]
    pub fn to_human_string(&self) -> String {
        format!(
            "Perceus-UI Inspect: schema={}, oxc={} B (valid={}), styles.json={} B (v{}, {} entries), txs={}, components={}, capabilities=[{}]",
            self.schema_hash,
            self.oxc_bytes,
            self.oxc_valid,
            self.styles_bytes,
            self.styles_json_version,
            self.style_record_count,
            self.transaction_count,
            self.component_count,
            self.required_capabilities.join(", ")
        )
    }
}
