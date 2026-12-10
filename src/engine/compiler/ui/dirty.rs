//! Read-equivalence-class dirty-bit allocation, multi-word 31-bit SMI masks,
//! budget merging (`PUI810`), and static component subtree dirty masks
//! (`docs/perceus-ui/implementation.md#3-dirty-paths`).
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use crate::engine::compiler::ui::diag::{UiDiagnostic, UiSpan};
use crate::engine::compiler::ui::model::{DomainId, ModelLayout};
use crate::engine::compiler::ui::module_graph::LinkedProgram;
use crate::engine::compiler::ui::summary::{ModelPath, ProgramSummaries, paths_related};

/// Number of usable dirty bits per 32-bit signed SMI word (`0..31`, keeping bit 31 clear).
pub const BITS_PER_DIRTY_WORD: usize = 31;

/// Multi-word dirty bitset (`words[w]` holds bits `31*w .. 31*(w+1)`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirtyMask {
    pub words: Vec<u32>,
}

impl DirtyMask {
    #[must_use]
    pub fn zero(word_count: usize) -> Self {
        Self {
            words: vec![0; word_count.max(1)],
        }
    }

    #[must_use]
    pub fn all(total_bits: usize, word_count: usize) -> Self {
        let wc = word_count.max(1);
        let mut words = vec![0u32; wc];
        for b in 0..total_bits {
            let w = b / BITS_PER_DIRTY_WORD;
            let bit = b % BITS_PER_DIRTY_WORD;
            if w < words.len() {
                words[w] |= 1u32 << bit;
            }
        }
        if total_bits == 0 {
            words[0] = 1;
        }
        Self { words }
    }

    pub fn set_bit(&mut self, bit_index: usize) {
        let w = bit_index / BITS_PER_DIRTY_WORD;
        let b = bit_index % BITS_PER_DIRTY_WORD;
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        self.words[w] |= 1u32 << b;
    }

    pub fn union_with(&mut self, other: &Self) {
        if other.words.len() > self.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        for (a, &b) in self.words.iter_mut().zip(other.words.iter()) {
            *a |= b;
        }
    }

    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        self.words
            .iter()
            .zip(other.words.iter())
            .any(|(&a, &b)| (a & b) != 0)
    }

    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }

    /// Format a TypeScript boolean condition testing whether `var_prefix` (`"__d"` -> `__d0`, `__d1`, ...)
    /// intersects this mask!
    #[must_use]
    pub fn ts_test_expr(&self, var_prefix: &str) -> String {
        let mut terms = Vec::new();
        for (w_idx, &mask) in self.words.iter().enumerate() {
            if mask != 0 {
                terms.push(format!("(({var_prefix}{w_idx} & {mask}) !== 0)"));
            }
        }
        if terms.is_empty() {
            "false".to_owned()
        } else if terms.len() == 1 {
            terms.into_iter().next().expect("len == 1")
        } else {
            format!("({})", terms.join(" || "))
        }
    }
}

#[derive(Clone, Debug)]
pub struct DirtyEquivalenceClass {
    pub bit_index: usize,
    pub paths: Vec<ModelPath>,
    pub reader_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedDirtyClass {
    pub domain_name: String,
    pub merged_paths: Vec<String>,
    pub into_path: String,
    pub reader_count: usize,
}

#[derive(Clone, Debug)]
pub struct DomainDirtyPlan {
    pub domain_id: DomainId,
    pub domain_name: String,
    pub classes: Vec<DirtyEquivalenceClass>,
    pub word_count: usize,
    /// Map from each read `ModelPath` to its allocated bit index.
    pub path_to_bit: BTreeMap<ModelPath, usize>,
}

impl DomainDirtyPlan {
    /// Compute the mask tested by reading `paths` (`implementation.md` 3.3 rule 3:
    /// union of own class bit and bits of all related ancestor/descendant read classes).
    #[must_use]
    pub fn read_mask_for<'a>(&self, paths: impl IntoIterator<Item = &'a ModelPath>) -> DirtyMask {
        let mut mask = DirtyMask::zero(self.word_count);
        for rp in paths {
            if let Some(&b) = self.path_to_bit.get(rp) {
                mask.set_bit(b);
            } else {
                for (known_path, &b) in &self.path_to_bit {
                    if paths_related(known_path, rp) || paths_related(rp, known_path) {
                        mask.set_bit(b);
                    }
                }
            }
        }
        mask
    }

    /// Compute the mask set by writing `paths` (`implementation.md` 3.2 & 3.3:
    /// every read class whose path is related to any written path `w` gets its bit set!).
    #[must_use]
    pub fn write_mask_for<'a>(&self, paths: impl IntoIterator<Item = &'a ModelPath>) -> DirtyMask {
        let mut mask = DirtyMask::zero(self.word_count);
        for wp in paths {
            for (read_path, &bit) in &self.path_to_bit {
                if paths_related(wp, read_path) {
                    mask.set_bit(bit);
                }
            }
        }
        mask
    }
}

#[derive(Clone, Debug)]
pub struct DirtyAllocation {
    pub domains: Vec<DomainDirtyPlan>,
    pub merged_classes: Vec<MergedDirtyClass>,
    /// Unconditional write mask per `tx_id` in its target domain.
    pub tx_unconditional_masks: Vec<DirtyMask>,
    /// Full (unconditional U conditional) write mask per `tx_id` in its target domain.
    pub tx_all_masks: Vec<DirtyMask>,
    /// Element-domain mask set by `tx_id` when mutating `d.items[i].f = v`: `Vec<(DomainId, DirtyMask)>`.
    pub tx_elem_domain_masks: Vec<Vec<(DomainId, DirtyMask)>>,
    /// Subtree dirty mask in Domain 0 (root model) per `comp_id`.
    pub component_root_subtree_masks: Vec<DirtyMask>,
    /// Dirty mask for `subscriptions(m, sub)` in Domain 0.
    pub subscription_mask: DirtyMask,
}

/// Allocate dirty bits by read-equivalence class across all mask domains, respecting
/// `dirty_bit_budget` per domain (default 62 = 2 SMI words) and emitting `PUI810` when merged.
pub fn allocate_dirty_bits(
    prog: &mut LinkedProgram,
    layout: &ModelLayout,
    summaries: &ProgramSummaries,
    dirty_bit_budget: usize,
) -> DirtyAllocation {
    let budget = dirty_bit_budget.max(1);
    let num_domains = layout.domains.len().max(1);
    let mut domains = Vec::with_capacity(num_domains);
    let mut merged_classes = Vec::new();

    for dom_id in 0..num_domains {
        let dom_name = layout
            .domains
            .get(dom_id)
            .map_or_else(|| format!("dom{dom_id}"), |d| d.name.clone());

        // 1. Gather `read_path -> set of reader_ids` for this domain.
        let mut path_readers: BTreeMap<ModelPath, BTreeSet<usize>> = BTreeMap::new();
        for reader in &summaries.readers {
            if reader.domain_id == dom_id {
                for p in &reader.paths {
                    path_readers.entry(p.clone()).or_default().insert(reader.id);
                }
            }
        }
        // IMPORTANT:
        // - When total distinct read paths fit within `budget` (`<= 62` in default mode), give each
        //   distinct read `ModelPath` its own dirty bit so independent fields read inside a single
        //   component (`m.ticks`, `m.selectedId`, `m.volume`, `m.rows.$structure`, `m.rows.$elements`)
        //   never falsely trigger unrelated `<For>` / sub-region updates!
        // - When `path_readers.len() > budget`, group by real reader sets first (keeping `ArrayStructure`
        //   and `ArrayElements` distinct) and merge down to `budget` (`PUI810`).
        let mut synthetic_tag = summaries.readers.len() + 10_000;
        let split_all_paths = path_readers.len() <= budget;
        for path in path_readers.keys().cloned().collect::<Vec<_>>() {
            if (split_all_paths
                || matches!(
                    path,
                    ModelPath::ArrayStructure(_) | ModelPath::ArrayElements(_)
                ))
                && let Some(rs) = path_readers.get_mut(&path)
            {
                rs.insert(synthetic_tag);
                synthetic_tag += 1;
            }
        }

        // 2. Group paths by identical `BTreeSet<usize>` reader set -> initial equivalence classes!
        let mut sig_to_paths: BTreeMap<BTreeSet<usize>, Vec<ModelPath>> = BTreeMap::new();
        for (path, rset) in &path_readers {
            sig_to_paths
                .entry(rset.clone())
                .or_default()
                .push(path.clone());
        }

        #[derive(Clone, Debug)]
        struct WorkingClass {
            paths: Vec<ModelPath>,
            readers: BTreeSet<usize>,
        }

        let mut working: Vec<WorkingClass> = sig_to_paths
            .into_iter()
            .map(|(readers, paths)| WorkingClass { paths, readers })
            .collect();

        // 3. Enforce `dirty_bit_budget`: merge deepest class with fewest real readers into parent!
        while working.len() > budget && working.len() > 1 {
            // Pick victim: maximum `max_depth`, tie-broken by minimum `real_reader_count`
            let mut victim_idx = 0usize;
            let mut best_key = (0usize, usize::MAX);
            for (idx, wc) in working.iter().enumerate() {
                let max_d = wc.paths.iter().map(ModelPath::depth).max().unwrap_or(0);
                let real_r = wc
                    .readers
                    .iter()
                    .filter(|&&r| r < summaries.readers.len())
                    .count();
                // compare: larger `max_d` wins; smaller `real_r` wins
                let key_better = max_d > best_key.0 || (max_d == best_key.0 && real_r < best_key.1);
                if idx == 0 || key_better {
                    best_key = (max_d, real_r);
                    victim_idx = idx;
                }
            }
            let victim = working.remove(victim_idx);
            let primary_victim_path = victim.paths[0].clone();
            let parent_path = primary_victim_path.parent();

            // Find class containing `parent_path` or a prefix of `primary_victim_path`; else shallowest class
            let target_idx = working
                .iter()
                .position(|wc| wc.paths.contains(&parent_path))
                .or_else(|| {
                    working.iter().position(|wc| {
                        wc.paths
                            .iter()
                            .any(|p| paths_related(p, &primary_victim_path))
                    })
                })
                .unwrap_or_else(|| {
                    working
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, wc)| {
                            wc.paths.iter().map(ModelPath::depth).min().unwrap_or(0)
                        })
                        .map_or(0, |(i, _)| i)
                });

            let into_display = working[target_idx].paths[0].display_name();
            let merged_names: Vec<String> =
                victim.paths.iter().map(ModelPath::display_name).collect();
            let real_r = victim
                .readers
                .iter()
                .filter(|&&r| r < summaries.readers.len())
                .count();
            merged_classes.push(MergedDirtyClass {
                domain_name: dom_name.clone(),
                merged_paths: merged_names,
                into_path: into_display,
                reader_count: real_r,
            });
            working[target_idx].paths.extend(victim.paths);
            working[target_idx].readers.extend(victim.readers);
        }

        let mut classes = Vec::with_capacity(working.len());
        let mut path_to_bit = BTreeMap::new();
        for (bit_index, wc) in working.into_iter().enumerate() {
            let real_r = wc
                .readers
                .iter()
                .filter(|&&r| r < summaries.readers.len())
                .count();
            for p in &wc.paths {
                path_to_bit.insert(p.clone(), bit_index);
            }
            classes.push(DirtyEquivalenceClass {
                bit_index,
                paths: wc.paths,
                reader_count: real_r,
            });
        }
        let word_count = if classes.is_empty() {
            1
        } else {
            classes.len().div_ceil(BITS_PER_DIRTY_WORD)
        };
        domains.push(DomainDirtyPlan {
            domain_id: dom_id,
            domain_name: dom_name,
            classes,
            word_count,
            path_to_bit,
        });
    }

    if !merged_classes.is_empty() {
        let entry_path = prog
            .modules
            .get(prog.entry_module)
            .map_or_else(|| "<entry>".to_owned(), |m| m.logical_path.clone());
        let sp = prog
            .app
            .as_ref()
            .map(|a| prog.span_of(a.module_id, a.span))
            .unwrap_or_else(|| UiSpan::point(entry_path, 1, 1));
        prog.diagnostics.push(UiDiagnostic::for_code(
            "PUI810",
            false,
            sp,
            format!(
                "{} dirty-bit equivalence class(es) exceeded budget ({budget}) and were merged into parent classes.",
                merged_classes.len()
            ),
            "Increase `dirty_bit_budget` if finer patch skipping is needed; correctness is unaffected (I7).",
        ));
    }

    // 4. Compute transaction masks strictly from `TxPlan::derive_write_sets()` (`Implementation §2.12`)
    //    and verify soundness condition (`Implementation §3.2`)!
    let tx_count = summaries.tx_plans.len();
    let mut tx_unconditional_masks = Vec::with_capacity(tx_count);
    let mut tx_all_masks = Vec::with_capacity(tx_count);
    let mut tx_elem_domain_masks = Vec::with_capacity(tx_count);

    for plan in &summaries.tx_plans {
        let dom = &domains[plan.domain_id.min(domains.len() - 1)];
        let (unconditional_writes, conditional_writes, element_domain_writes) =
            plan.derive_write_sets();
        let unc = dom.write_mask_for(&unconditional_writes);
        let mut all_w = unconditional_writes;
        all_w.extend(conditional_writes);
        let all_m = dom.write_mask_for(&all_w);

        // Soundness verification: every related `(write, read)` pair MUST intersect!
        for wp in &all_w {
            for r in &summaries.readers {
                if r.domain_id == dom.domain_id {
                    for rp in &r.paths {
                        if paths_related(wp, rp) {
                            let rm = dom.read_mask_for(std::iter::once(rp));
                            debug_assert!(
                                all_m.intersects(&rm),
                                "dirty-bit soundness violated for write {wp:?} vs read {rp:?}"
                            );
                        }
                    }
                }
            }
        }

        let mut ed_masks: BTreeMap<DomainId, DirtyMask> = BTreeMap::new();
        for (edom_id, epath) in &element_domain_writes {
            if let Some(edom) = domains.get(*edom_id) {
                let m = edom.write_mask_for(std::iter::once(epath));
                ed_masks
                    .entry(*edom_id)
                    .or_insert_with(|| DirtyMask::zero(edom.word_count))
                    .union_with(&m);
            }
        }

        tx_unconditional_masks.push(unc);
        tx_all_masks.push(all_m);
        tx_elem_domain_masks.push(ed_masks.into_iter().collect());
    }

    // 5. Compute static Component Subtree Dirty Masks in Domain 0 (root model) to fixpoint!
    let root_wc = domains[0].word_count;
    let mut comp_masks: Vec<DirtyMask> = summaries
        .components
        .iter()
        .map(|cs| {
            let mut m = DirtyMask::zero(root_wc);
            for &rid in &cs.reader_ids {
                let r = &summaries.readers[rid];
                if r.domain_id == 0 {
                    m.union_with(&domains[0].read_mask_for(&r.paths));
                }
            }
            m
        })
        .collect();

    for _ in 0..summaries.components.len() + 1 {
        let mut changed = false;
        for cid in 0..summaries.components.len() {
            let children: Vec<usize> = summaries.components[cid]
                .child_components
                .iter()
                .copied()
                .collect();
            for child in children {
                let child_m = comp_masks[child].clone();
                let before = comp_masks[cid].clone();
                comp_masks[cid].union_with(&child_m);
                if comp_masks[cid] != before {
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    let subscription_mask = summaries
        .subscription_reader_id
        .map(|rid| domains[0].read_mask_for(&summaries.readers[rid].paths))
        .unwrap_or_else(|| DirtyMask::zero(root_wc));

    DirtyAllocation {
        domains,
        merged_classes,
        tx_unconditional_masks,
        tx_all_masks,
        tx_elem_domain_masks,
        component_root_subtree_masks: comp_masks,
        subscription_mask,
    }
}
