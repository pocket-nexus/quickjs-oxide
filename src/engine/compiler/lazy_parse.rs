//! The hand-off between the two modes of the same parser. A source unit owns
//! the resolved scopes, never runtime values or a second lexer. Its children
//! borrow it for one lowering at a time, before executing any guest code.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use oxide_core::vm::compile::Compiler;

use super::backend::LowerError;
use super::hir::{
    DebugInfoMode, FunctionBodyKind, FunctionId, FunctionKind, HirFunction, HirTree,
    LexerCheckpoint,
};
use super::parser::context::Parser;
use super::resolution::resolve_single_function_hir;
use super::{CompileTreeError, MAX_BYTECODE_STACK};
use crate::source::coordinates::{LineColumn, QuickJsSourceIndex, QuickJsSourceLocator};
use crate::source::text::SourceText;

/// Limit the lifetime extension caused by a single escaping closure. A hard
/// heap cap cannot account for host-side parser tables, so opts out too.
const MAX_SOURCE: usize = 8 << 20;
const MAX_FUNCTIONS: usize = 32_768;

/// Large bodies may need the reachable-block stack check in pass two. Keep
/// them (and therefore any surrounding, larger bodies) on the eager path.
/// Synthetic class functions are interleaved with the surrounding grammar.
pub(super) fn can_defer(f: &HirFunction) -> bool {
    !f.class_constructor
        && f.source.range.as_ref().is_some_and(|range| {
            range.end.as_usize() - range.start.as_usize() < MAX_BYTECODE_STACK / 2
        })
        && f.outline.as_ref().is_some_and(|o| {
            o.resume_checkpoint.is_some()
                && matches!(
                    o.body_kind,
                    FunctionBodyKind::Function { .. } | FunctionBodyKind::Arrow { .. }
                )
        })
}

/// Avoid retaining the entire parser arena for a single tiny anonymous
/// expression (often immediately invoked) in a script, or a
/// tiny function surrounded by unrelated text. 'with' is a backend early
/// error, so preserve child-first error order for the whole source.
pub(super) fn admit(compiler: &Compiler<'_>, tree: &HirTree<'_>, debug: DebugInfoMode) -> bool {
    let size = tree.source.raw_bytes().len();
    if debug != DebugInfoMode::Full
        || !compiler.allows_deferred()
        || size > MAX_SOURCE
        || !(2..=MAX_FUNCTIONS).contains(&tree.functions.len())
        || (tree.functions.len() == 2
            && size < 512
            && tree.func(0).kind == FunctionKind::Script
            && tree
                .func(1)
                .function_name
                .is_none_or(|id| tree.names.name(id).is_empty()))
    {
        return false;
    }
    let mut covered = 0;
    let mut end = 0;
    for f in tree.functions.iter().flatten() {
        if f.has_with_statement {
            return false;
        }
        if can_defer(f)
            && let Some(range) = &f.source.range
        {
            // Outlines are in encounter order. Don't count nested text twice.
            covered += range
                .end
                .as_usize()
                .saturating_sub(end.max(range.start.as_usize()));
            end = end.max(range.end.as_usize());
        }
    }
    covered > 0 && (size <= 64 * 1024 || covered >= size / 8)
}

pub(super) struct LazyCompilationState {
    pub tree: RefCell<HirTree<'static>>,
    pub source: Rc<SourceText>,
    pub filename: Rc<str>,
    checkpoints: Vec<LineColumn>,
    children: Vec<Cell<usize>>,
}

impl LazyCompilationState {
    pub fn new(tree: HirTree<'_>, source: Rc<SourceText>) -> Result<Rc<Self>, CompileTreeError> {
        debug_assert!(std::ptr::eq(tree.source.as_ref(), source.as_ref()));
        let checkpoints = QuickJsSourceLocator::from_bytes(source.raw_bytes())
            .index()
            .map_err(|e| CompileTreeError::Lower(LowerError::Internal(e.to_string())))?
            .into_checkpoints();
        let children = tree
            .functions
            .iter()
            .map(|f| {
                Cell::new(
                    f.as_ref()
                        .and_then(|f| f.outline.as_ref())
                        .map_or(0, |o| o.direct_children.len()),
                )
            })
            .collect();
        let filename = Rc::from(tree.filename.to_utf8_lossy());
        // The parser has finished borrowing the carrier. Take the arena and
        // names, leaving the exact carrier separately borrowable for pass two.
        let tree = HirTree {
            functions: tree.functions,
            names: tree.names,
            filename: tree.filename,
            source: Cow::Owned(SourceText::from_utf8("")),
            module: tree.module,
            path_scratch: tree.path_scratch,
            pending_unsupported: None,
        };
        #[cfg(any(test, feature = "test-support"))]
        diagnostics::retain(source.raw_bytes().len());
        Ok(Rc::new(Self {
            tree: RefCell::new(tree),
            source,
            filename,
            checkpoints,
            children,
        }))
    }

    pub fn index(&self) -> QuickJsSourceIndex<'_> {
        QuickJsSourceIndex::from_checkpoints(self.source.raw_bytes(), &self.checkpoints)
    }

    /// No allocation or user callbacks. Only call after installing the entire
    /// template. Keep lexical parents for private names, parameters and any
    /// resolution-cache miss until the last dependent subtree commits.
    pub fn on_commit(&self, tree: &mut HirTree<'_>, completed: &[FunctionId]) {
        for &id in completed {
            tree.func_mut(id).outline = None;
            let mut cursor = id;
            while self.children[cursor].get() == 0 && tree.func(cursor).outline.is_none() {
                let Some(parent) = tree.take_func(cursor).parent else {
                    break;
                };
                cursor = parent.function;
                let count = &self.children[cursor];
                count.set(count.get() - 1);
            }
        }
    }
}

/// Both eager and deferred bodies take this path. Only optional lookup hints
/// are consumed on failure. The checkpoint, names and lexical skeletons
/// survive, so retry also works through the uncached resolver.
pub(super) fn materialize(
    tree: &mut HirTree<'_>,
    id: FunctionId,
    source: &SourceText,
    skip: Vec<(FunctionId, Option<LexerCheckpoint>)>,
    captured_locals: &[bool],
) -> Result<Box<HirFunction>, CompileTreeError> {
    let module_has_import_meta = id == 0 && tree.module.as_ref().is_some_and(|m| m.has_import_meta);
    let skeleton = tree.take_func(id);
    #[cfg(any(test, feature = "test-support"))]
    if id != 0 {
        diagnostics::parsed(skeleton.outline.as_ref().unwrap().own_bytes);
    }
    let result = Parser::materialize_function_hir(
        source,
        &mut tree.names,
        tree.module.is_some(),
        module_has_import_meta,
        &skeleton,
        skip,
    );
    tree.functions[id] = Some(skeleton);
    let (function, module) = result.map_err(CompileTreeError::Front)?;
    resolve_single_function_hir(tree, id, function, module.as_ref(), captured_locals)
        .map_err(CompileTreeError::Front)
}

#[cfg(test)]
thread_local! {
    /// Fail after staging a complete tree and before making it visible.
    pub(super) static FAIL_INSTALL: Cell<bool> = const { Cell::new(false) };
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod diagnostics {
    use super::*;

    /// Per-thread cumulative work, excluding script, module and eval roots.
    /// Counts attempts (including retries). Source bytes exclude direct
    /// nested function ranges. Bytecode bytes count instructions only.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ParseWork {
        pub preparsed: usize,
        pub preparsed_bytes: usize,
        pub full: usize,
        pub full_bytes: usize,
        pub generated: usize,
        pub instruction_bytes: usize,
        /// Live raw input bytes owned for recovery, counted once per source
        /// unit. Excludes syntax tables and debug copies on the runtime heap.
        pub retained_source: usize,
    }

    thread_local! {
        static WORK: Cell<ParseWork> = Cell::default();
    }

    pub fn parse_work() -> ParseWork {
        WORK.get()
    }

    pub(in crate::engine::compiler) fn outline(tree: &mut HirTree<'_>) {
        let mut work = WORK.get();
        for id in 1..tree.functions.len() {
            let function = tree.func(id);
            let mut bytes = 0;
            if let Some(range) = &function.source.range {
                let mut cursor = range.start;
                for &child in &function.outline.as_ref().unwrap().direct_children {
                    if let Some(child) = &tree.func(child).source.range {
                        bytes += child
                            .start
                            .min(range.end)
                            .as_usize()
                            .saturating_sub(cursor.as_usize());
                        cursor = cursor.max(child.end);
                    }
                }
                bytes += range.end.as_usize().saturating_sub(cursor.as_usize());
            }
            tree.func_mut(id).outline.as_mut().unwrap().own_bytes = bytes;
            work.preparsed += 1;
            work.preparsed_bytes += bytes;
        }
        WORK.set(work);
    }

    pub(super) fn parsed(bytes: usize) {
        WORK.update(|w| ParseWork {
            full: w.full + 1,
            full_bytes: w.full_bytes + bytes,
            ..w
        });
    }

    pub(in crate::engine::compiler) fn generated(bytes: usize) {
        WORK.update(|w| ParseWork {
            generated: w.generated + 1,
            instruction_bytes: w.instruction_bytes + bytes,
            ..w
        });
    }

    pub(super) fn retain(bytes: usize) {
        WORK.update(|w| ParseWork {
            retained_source: w.retained_source + bytes,
            ..w
        });
    }

    impl Drop for LazyCompilationState {
        fn drop(&mut self) {
            let _ = WORK.try_with(|work| {
                work.update(|w| ParseWork {
                    retained_source: w.retained_source - self.source.raw_bytes().len(),
                    ..w
                })
            });
        }
    }
}
