//! Native Perceus-UI v4 (Composable FBIP Elm + Declarative TSX + Tailwind) compiler.
//!
//! Built directly on QuickJS-Oxide's formal ECMAScript [`crate::engine::compiler::lexer::Lexer`]
//! and single-pass TypeScript [`crate::engine::compiler::parser::context::Parser`], lowering
//! multi-module `.ts` / `.tsx` applications directly inside `quickjs-oxide`:
//! - Optical `Focus<T>` / `$focus(...)` slice & array-element lenses (`TREE_BORROW`);
//! - Imperative `defineTx` / `$tx` / `bindTx` draft blocks into pure Perceus-FBIP
//!   `State -> State` reducers + typed `__step_elm_app_N` linear dispatchers;
//! - Declarative JSX/TSX (`<View>`, `<Text>`, `<Image>`, `<Show>`, `<Switch>/<Match>`,
//!   `<For>`, `<Index>`, `<Slot />`, custom components) into zero-VNode `SlotBank`
//!   mount/patch bytecode with `DirtyPathMask` O(1) subtree skip guards and
//!   zero-closure `CaptureBank` event tables;
//! - Compile-time `tw` / `cn` / `twVariants` expansion into integer `styleId`s +
//!   `styles.json`, and `#RRGGBB` -> ABGR `0xAABBGGRR` color literals.

mod elm;
mod jsx;
mod styles;
mod tokens;

use std::path::{Path, PathBuf};

use oxide_core::{FxHashMap, FxHashSet};

use crate::engine::compiler::lexer::{Keyword, Punctuator};
use crate::engine::compiler::parser::context::Parser;

use self::elm::{ElmRegistry, inject_elm_app_steppers};
use self::jsx::{ComponentParamAnalysis, transform_module_ui};
use self::styles::StyleTable;
use self::tokens::{
    UiTokKind, UiToken, err_at, find_matching_delim, is_valid_ident, scan_interfaces, tokenize_ui,
    unquote_string_literal,
};

/// Host property ID mapping target for lowered JSX intrinsic props.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiTarget {
    /// Generic Perceus-UI `RenderHost` (`PROP_X`, `PROP_Y`, `PROP_BG_COLOR`, ...).
    #[default]
    Generic,
    /// Embedded PocketJS 1:1 `globalThis.ui` (`POCKET_PROP_INSET_L`, ...).
    Pocket,
}

/// Configuration for bundling and lowering a Perceus-UI application.
#[derive(Clone, Debug)]
pub struct UiBundleOptions {
    /// Target host property namespace (`Generic` vs `Pocket`).
    pub target: UiTarget,
    /// Starting integer `styleId` assigned to compiled Tailwind class strings.
    pub style_base: i32,
    /// Strip TypeScript type annotations after UI lowering using the formal `Parser`.
    pub strip_types: bool,
    /// Optional explicit filesystem path to `packages/perceus-ui/src/index.ts`.
    pub runtime_entry: Option<PathBuf>,
}

impl Default for UiBundleOptions {
    fn default() -> Self {
        Self {
            target: UiTarget::Generic,
            style_base: 100,
            strip_types: false,
            runtime_entry: None,
        }
    }
}

/// Output of the Perceus-UI bundler and compiler.
#[derive(Clone, Debug)]
pub struct UiBundleOutput {
    /// Combined classic TypeScript (or JavaScript if `strip_types`) script ready for
    /// `compile_script_image_with_ts` or `Context::eval_bytes_with_options`.
    pub code: String,
    /// Deterministic JSON object mapping normalized Tailwind class strings to integer `styleId`s.
    pub styles_json: String,
    /// Number of unique `styleId` entries emitted into `styles_json`.
    pub style_count: usize,
}

/// Bundles and lowers a Perceus-UI `.ts` / `.tsx` entry file from the local filesystem.
pub fn bundle_ui_file(
    entry_path: &Path,
    options: &UiBundleOptions,
) -> Result<UiBundleOutput, String> {
    let canonical_entry =
        std::fs::canonicalize(entry_path).map_err(|e| format!("{}: {e}", entry_path.display()))?;
    let entry_key = canonical_entry.to_string_lossy().into_owned();
    let runtime_override = match &options.runtime_entry {
        Some(p) => Some(std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()))?),
        None => None,
    };

    bundle_ui_with_loader(&entry_key, options, |importer, specifier| {
        let resolved = if importer.is_empty() {
            PathBuf::from(specifier)
        } else {
            resolve_fs_specifier(Path::new(importer), specifier, runtime_override.as_deref())?
        };
        let canon =
            std::fs::canonicalize(&resolved).map_err(|e| format!("{}: {e}", resolved.display()))?;
        let src =
            std::fs::read_to_string(&canon).map_err(|e| format!("{}: {e}", canon.display()))?;
        Ok((canon.to_string_lossy().into_owned(), src))
    })
}

/// Bundles and lowers a Perceus-UI module graph using a caller-supplied module resolver.
///
/// `loader(importer_key, specifier)` returns `(canonical_module_key, source_text)`.
/// For the initial entry load, `importer_key` is `""` and `specifier` is `entry_key`.
pub fn bundle_ui_with_loader<F>(
    entry_key: &str,
    options: &UiBundleOptions,
    mut loader: F,
) -> Result<UiBundleOutput, String>
where
    F: FnMut(&str, &str) -> Result<(String, String), String>,
{
    let mut visiting = FxHashSet::default();
    let mut visited = FxHashSet::default();
    let mut ordered_modules: Vec<(String, String)> = Vec::new();

    collect_modules_dfs(
        "",
        entry_key,
        &mut loader,
        &mut visiting,
        &mut visited,
        &mut ordered_modules,
    )?;

    let mut elm = ElmRegistry::new();
    for (mod_key, stripped_src) in &ordered_modules {
        scan_interfaces(stripped_src, &mut elm.interfaces)
            .map_err(|e| format!("{mod_key}: {e}"))?;
    }

    let mut style_table = StyleTable::new(options.style_base);
    let mut comp_registry: FxHashMap<String, ComponentParamAnalysis> = FxHashMap::default();
    let mut fn_param_first_types: FxHashMap<String, String> = FxHashMap::default();
    let mut fn_return_types: FxHashMap<String, String> = FxHashMap::default();

    let mut lowered_chunks = Vec::with_capacity(ordered_modules.len());
    for (mod_key, stripped_src) in &ordered_modules {
        let transformed = transform_module_ui(
            stripped_src,
            &mut style_table,
            &mut comp_registry,
            &mut elm,
            &mut fn_param_first_types,
            &mut fn_return_types,
            options.target,
        )
        .map_err(|e| format!("{mod_key}: {e}"))?;
        lowered_chunks.push(transformed);
    }

    let combined = lowered_chunks.join("\n\n");
    let with_steppers =
        inject_elm_app_steppers(&combined, &fn_param_first_types, &fn_return_types, &mut elm)?;

    let final_code = if options.strip_types {
        Parser::strip_typescript_script(&with_steppers).map_err(|e| e.to_string())?
    } else {
        with_steppers
    };

    let styles_json = style_table.to_json();
    let style_count = style_table.entries.len();
    Ok(UiBundleOutput {
        code: final_code,
        styles_json,
        style_count,
    })
}

fn collect_modules_dfs<F>(
    importer: &str,
    specifier: &str,
    loader: &mut F,
    visiting: &mut FxHashSet<String>,
    visited: &mut FxHashSet<String>,
    ordered: &mut Vec<(String, String)>,
) -> Result<(), String>
where
    F: FnMut(&str, &str) -> Result<(String, String), String>,
{
    let (canon_key, raw_src) = loader(importer, specifier)?;
    if visited.contains(&canon_key) {
        return Ok(());
    }
    if !visiting.insert(canon_key.clone()) {
        return Err(format!(
            "circular module dependency involving `{canon_key}`"
        ));
    }

    let normalized_src =
        tokens::normalize_raw_jsx_text(&raw_src).map_err(|e| format!("{canon_key}: {e}"))?;
    let stripped = strip_imports_and_exports_with_deps(&normalized_src)
        .map_err(|e| format!("{canon_key}: {e}"))?;
    for dep_spec in &stripped.dependencies {
        collect_modules_dfs(&canon_key, dep_spec, loader, visiting, visited, ordered)?;
    }

    visiting.remove(&canon_key);
    visited.insert(canon_key.clone());

    let rewritten = apply_module_aliases(
        &stripped.code,
        &stripped.namespace_imports,
        &stripped.ident_aliases,
    )
    .map_err(|e| format!("{canon_key}: {e}"))?;
    ordered.push((canon_key, rewritten));
    Ok(())
}

fn resolve_fs_specifier(
    importer_file: &Path,
    specifier: &str,
    runtime_override: Option<&Path>,
) -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().ok();
    resolve_fs_specifier_with_cwd(importer_file, specifier, runtime_override, cwd.as_deref())
}

fn resolve_fs_specifier_with_cwd(
    importer_file: &Path,
    specifier: &str,
    runtime_override: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<PathBuf, String> {
    if specifier == "perceus-ui" || specifier == "@perceus/ui" {
        if let Some(rt) = runtime_override {
            return Ok(rt.to_path_buf());
        }
        if let Some(found) = find_perceus_ui_entry(importer_file.parent()) {
            return Ok(found);
        }
        if let Some(found) = find_perceus_ui_entry(cwd) {
            return Ok(found);
        }
        return Err(format!(
            "unable to locate `perceus-ui` runtime from `{}`; pass `--ui-runtime <path/to/index.ts>` or install `perceus-ui` under `node_modules/` or `packages/perceus-ui/src/index.ts`",
            importer_file.display()
        ));
    }

    let base_dir = importer_file.parent().unwrap_or_else(|| Path::new("."));
    let candidate_base = if Path::new(specifier).is_absolute() {
        PathBuf::from(specifier)
    } else {
        base_dir.join(specifier)
    };

    if candidate_base.is_file() {
        return Ok(candidate_base);
    }
    for ext in ["ts", "tsx", "js", "jsx"] {
        let with_ext = add_extension(&candidate_base, ext);
        if with_ext.is_file() {
            return Ok(with_ext);
        }
    }
    for index_name in ["index.ts", "index.tsx", "index.js", "index.jsx"] {
        let idx = candidate_base.join(index_name);
        if idx.is_file() {
            return Ok(idx);
        }
    }

    Err(format!(
        "cannot resolve import `{specifier}` from `{}`",
        importer_file.display()
    ))
}

fn add_extension(base: &Path, ext: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(".");
    os.push(ext);
    PathBuf::from(os)
}

fn find_perceus_ui_entry(start_dir: Option<&Path>) -> Option<PathBuf> {
    let mut dir = start_dir?;
    loop {
        let workspace_pkg = dir.join("packages/perceus-ui/src/index.ts");
        if workspace_pkg.is_file() {
            return Some(workspace_pkg);
        }
        let sibling_src = dir.join("src/index.ts");
        if sibling_src.is_file() && dir.ends_with("perceus-ui") {
            return Some(sibling_src);
        }
        let node_mod = dir.join("node_modules/perceus-ui/src/index.ts");
        if node_mod.is_file() {
            return Some(node_mod);
        }
        let scoped_mod = dir.join("node_modules/@perceus/ui/src/index.ts");
        if scoped_mod.is_file() {
            return Some(scoped_mod);
        }
        dir = dir.parent()?;
    }
}

struct StrippedModule {
    code: String,
    dependencies: Vec<String>,
    namespace_imports: FxHashSet<String>,
    ident_aliases: FxHashMap<String, String>,
}

/// Strips top-level `import` / `export` syntax and collects module dependencies
/// using the formal [`crate::engine::compiler::lexer::Lexer`] token stream.
///
/// Preserves newlines inside removed import/export lines so original line
/// numbers stay closely aligned for diagnostics.
fn strip_imports_and_exports_with_deps(src: &str) -> Result<StrippedModule, String> {
    let tokens = tokenize_ui(src)?;
    let mut dependencies = Vec::new();
    let mut seen_deps = FxHashSet::default();
    let mut namespace_imports = FxHashSet::default();
    let mut ident_aliases = FxHashMap::default();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.is_punct(Punctuator::LeftBrace) {
            brace_depth += 1;
            i += 1;
            continue;
        }
        if tok.is_punct(Punctuator::RightBrace) {
            brace_depth = brace_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        if brace_depth == 0 {
            if tok.kind == UiTokKind::Keyword(Keyword::Import) {
                // Ignore `import.meta` and dynamic `import(...)`
                let next_kind = tokens.get(i + 1).map(|t| t.kind);
                if !matches!(
                    next_kind,
                    Some(UiTokKind::Punct(Punctuator::Dot | Punctuator::LeftParen))
                ) {
                    let (next_i, end_byte) = parse_import_statement_tokens(
                        src,
                        &tokens,
                        i,
                        &mut dependencies,
                        &mut seen_deps,
                        &mut namespace_imports,
                        &mut ident_aliases,
                    )?;
                    edits.push((
                        tok.start,
                        end_byte,
                        preserve_newlines(&src[tok.start..end_byte]),
                    ));
                    i = next_i;
                    continue;
                }
            }

            if tok.kind == UiTokKind::Keyword(Keyword::Export)
                && let Some((next_i, end_byte, replacement)) = parse_export_statement_tokens(
                    src,
                    &tokens,
                    i,
                    &mut dependencies,
                    &mut seen_deps,
                )?
            {
                edits.push((tok.start, end_byte, replacement));
                i = next_i;
                continue;
            }
        }

        i += 1;
    }

    let mut out = String::with_capacity(src.len());
    let mut cursor = 0usize;
    for (start, end, rep) in edits {
        if start > cursor {
            out.push_str(&src[cursor..start]);
        }
        out.push_str(&rep);
        cursor = end;
    }
    if cursor < src.len() {
        out.push_str(&src[cursor..]);
    }

    Ok(StrippedModule {
        code: out,
        dependencies,
        namespace_imports,
        ident_aliases,
    })
}

fn preserve_newlines(slice: &str) -> String {
    let mut out = String::new();
    for b in slice.bytes() {
        if b == b'\n' {
            out.push('\n');
        }
    }
    out
}

fn parse_import_statement_tokens(
    src: &str,
    tokens: &[UiToken],
    import_idx: usize,
    dependencies: &mut Vec<String>,
    seen_deps: &mut FxHashSet<String>,
    namespace_imports: &mut FxHashSet<String>,
    ident_aliases: &mut FxHashMap<String, String>,
) -> Result<(usize, usize), String> {
    let start_byte = tokens[import_idx].start;
    let mut q = import_idx + 1;
    if q >= tokens.len() {
        return Err(err_at(src, start_byte, "malformed `import` statement"));
    }

    // Side-effect import: `import "./foo";`
    if tokens[q].kind == UiTokKind::String {
        let spec = unquote_string_literal(tokens[q].text(src))?;
        if seen_deps.insert(spec.clone()) {
            dependencies.push(spec);
        }
        let mut end_byte = tokens[q].end;
        q += 1;
        if q < tokens.len() && tokens[q].is_punct(Punctuator::Semicolon) {
            end_byte = tokens[q].end;
            q += 1;
        }
        return Ok((q, end_byte));
    }

    // Detect `import type ...` (still record module dependency when it's not circular? Wait:
    // pure `import type` only needs interfaces; skip adding to runtime dependency graph only if
    // it's purely type-only, OR wait: Perceus-UI `scan_interfaces` NEEDS interfaces imported via
    // `import type { State } from "./state"`, so keep loading non-cyclic deps unless it's a `.d.ts`).
    let clause_start = tokens[q].start;
    let mut brace_depth = 0usize;
    let mut from_idx: Option<usize> = None;

    while q < tokens.len() {
        let t = tokens[q];
        if t.is_punct(Punctuator::LeftBrace) {
            brace_depth += 1;
        } else if t.is_punct(Punctuator::RightBrace) {
            brace_depth = brace_depth.saturating_sub(1);
        } else if brace_depth == 0
            && t.is_word(src, "from")
            && q + 1 < tokens.len()
            && tokens[q + 1].kind == UiTokKind::String
        {
            from_idx = Some(q);
            break;
        } else if brace_depth == 0 && t.is_punct(Punctuator::Semicolon) {
            break;
        }
        q += 1;
    }

    let Some(fi) = from_idx else {
        return Err(err_at(src, start_byte, "malformed `import` statement"));
    };

    let clause = src[clause_start..tokens[fi].start].trim();
    record_import_clause_bindings(clause, namespace_imports, ident_aliases)?;

    let spec_tok = tokens[fi + 1];
    let spec = unquote_string_literal(spec_tok.text(src))?;
    if seen_deps.insert(spec.clone()) {
        dependencies.push(spec);
    }

    let mut next_i = fi + 2;
    let mut end_byte = spec_tok.end;
    if next_i < tokens.len() && tokens[next_i].is_punct(Punctuator::Semicolon) {
        end_byte = tokens[next_i].end;
        next_i += 1;
    }
    Ok((next_i, end_byte))
}

fn record_import_clause_bindings(
    mut clause: &str,
    namespace_imports: &mut FxHashSet<String>,
    ident_aliases: &mut FxHashMap<String, String>,
) -> Result<(), String> {
    if let Some(rest) = clause.strip_prefix("type")
        && rest
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_whitespace() || *c == b'{' || *c == b'*')
    {
        clause = rest.trim_start();
    }

    // `* as NS`
    if let Some(rest) = clause.strip_prefix('*') {
        let rest = rest.trim_start();
        if let Some(after_as) = rest.strip_prefix("as") {
            let ns = after_as.trim();
            if is_valid_ident(ns) {
                namespace_imports.insert(ns.to_owned());
            }
        }
        return Ok(());
    }

    // Optional `DefaultIdent, { ... }`
    if let Some(brace_idx) = clause.find('{') {
        let close_idx = find_matching_delim(clause, brace_idx, b'{', b'}')?;
        let inner = &clause[brace_idx + 1..close_idx];
        for raw_item in inner.split(',') {
            let mut item = raw_item.trim();
            if item.is_empty() {
                continue;
            }
            if let Some(r) = item.strip_prefix("type")
                && r.as_bytes()
                    .first()
                    .is_some_and(|c| c.is_ascii_whitespace())
            {
                item = r.trim_start();
            }
            if let Some((orig, alias)) = split_as_alias(item)
                && orig != alias
                && is_valid_ident(orig)
                && is_valid_ident(alias)
            {
                ident_aliases.insert(alias.to_owned(), orig.to_owned());
            }
        }
    }
    Ok(())
}

fn split_as_alias(item: &str) -> Option<(&str, &str)> {
    let mut parts = item.split_whitespace();
    let orig = parts.next()?;
    let kw = parts.next()?;
    let alias = parts.next()?;
    if kw == "as" && parts.next().is_none() {
        Some((orig, alias))
    } else {
        None
    }
}

fn parse_export_statement_tokens(
    src: &str,
    tokens: &[UiToken],
    export_idx: usize,
    dependencies: &mut Vec<String>,
    seen_deps: &mut FxHashSet<String>,
) -> Result<Option<(usize, usize, String)>, String> {
    let q = export_idx + 1;
    if q >= tokens.len() {
        return Ok(None);
    }

    // 1. `export * [as NS] from "spec";`
    if tokens[q].is_punct(Punctuator::Multiply) {
        let mut s = q + 1;
        let mut ns_alias: Option<String> = None;
        if s + 1 < tokens.len()
            && tokens[s].is_word(src, "as")
            && tokens[s + 1].kind == UiTokKind::Ident
        {
            ns_alias = Some(tokens[s + 1].text(src).to_owned());
            s += 2;
        }
        if s + 1 < tokens.len()
            && tokens[s].is_word(src, "from")
            && tokens[s + 1].kind == UiTokKind::String
        {
            let spec = unquote_string_literal(tokens[s + 1].text(src))?;
            if seen_deps.insert(spec.clone()) {
                dependencies.push(spec);
            }
            let mut end_byte = tokens[s + 1].end;
            let mut next_i = s + 2;
            if next_i < tokens.len() && tokens[next_i].is_punct(Punctuator::Semicolon) {
                end_byte = tokens[next_i].end;
                next_i += 1;
            }
            let _ = ns_alias;
            return Ok(Some((
                next_i,
                end_byte,
                preserve_newlines(&src[tokens[export_idx].start..end_byte]),
            )));
        }
        return Ok(None);
    }

    // 2. `export [type] { ... } [from "spec"];`
    let mut is_type_export = false;
    let mut brace_i = q;
    if tokens[q].is_word(src, "type")
        && q + 1 < tokens.len()
        && tokens[q + 1].is_punct(Punctuator::LeftBrace)
    {
        is_type_export = true;
        brace_i = q + 1;
    }
    if brace_i < tokens.len() && tokens[brace_i].is_punct(Punctuator::LeftBrace) {
        let close_b_byte = find_matching_delim(src, tokens[brace_i].start, b'{', b'}')?;
        let mut close_i = brace_i;
        while close_i < tokens.len() && tokens[close_i].start < close_b_byte {
            close_i += 1;
        }
        let inner = &src[tokens[brace_i].start + 1..close_b_byte];
        let after_i = close_i + 1;

        let mut alias_consts = String::new();
        if !is_type_export {
            for raw_item in inner.split(',') {
                let mut item = raw_item.trim();
                if let Some(r) = item.strip_prefix("type")
                    && r.as_bytes()
                        .first()
                        .is_some_and(|c| c.is_ascii_whitespace())
                {
                    item = r.trim_start();
                }
                if let Some((orig, alias)) = split_as_alias(item)
                    && orig != alias
                    && is_valid_ident(orig)
                    && is_valid_ident(alias)
                {
                    alias_consts.push_str(&format!("const {alias} = {orig};\n"));
                }
            }
        }

        if after_i + 1 < tokens.len()
            && tokens[after_i].is_word(src, "from")
            && tokens[after_i + 1].kind == UiTokKind::String
        {
            let spec = unquote_string_literal(tokens[after_i + 1].text(src))?;
            if seen_deps.insert(spec.clone()) {
                dependencies.push(spec);
            }
            let mut end_byte = tokens[after_i + 1].end;
            let mut next_i = after_i + 2;
            if next_i < tokens.len() && tokens[next_i].is_punct(Punctuator::Semicolon) {
                end_byte = tokens[next_i].end;
                next_i += 1;
            }
            let rep = if alias_consts.is_empty() {
                preserve_newlines(&src[tokens[export_idx].start..end_byte])
            } else {
                alias_consts
            };
            return Ok(Some((next_i, end_byte, rep)));
        }

        let mut end_byte = close_b_byte + 1;
        let mut next_i = after_i;
        if next_i < tokens.len() && tokens[next_i].is_punct(Punctuator::Semicolon) {
            end_byte = tokens[next_i].end;
            next_i += 1;
        }
        let rep = if alias_consts.is_empty() {
            preserve_newlines(&src[tokens[export_idx].start..end_byte])
        } else {
            alias_consts
        };
        return Ok(Some((next_i, end_byte, rep)));
    }

    // 3. `export default ...`
    if tokens[q].kind == UiTokKind::Keyword(Keyword::Default) {
        let after_def_i = q + 1;
        if after_def_i < tokens.len() {
            let next_tok = tokens[after_def_i];
            if matches!(
                next_tok.kind,
                UiTokKind::Keyword(Keyword::Function | Keyword::Class)
            ) || (next_tok.is_word(src, "async")
                && after_def_i + 1 < tokens.len()
                && tokens[after_def_i + 1].kind == UiTokKind::Keyword(Keyword::Function))
            {
                return Ok(Some((
                    after_def_i,
                    next_tok.start,
                    preserve_newlines(&src[tokens[export_idx].start..next_tok.start]),
                )));
            }
            // `export default expr;` -> strip `export default` as expression statement `void (expr)` or bare statement
            return Ok(Some((
                after_def_i,
                next_tok.start,
                format!(
                    "{}void ",
                    preserve_newlines(&src[tokens[export_idx].start..next_tok.start])
                ),
            )));
        }
    }

    // 4. `export const|let|var|function|async|class|interface|type|enum|declare|abstract ...` -> strip `export `
    let kw_tok = tokens[q];
    let is_decl_start = matches!(
        kw_tok.kind,
        UiTokKind::Keyword(
            Keyword::Const | Keyword::Var | Keyword::Function | Keyword::Class | Keyword::Enum
        )
    ) || matches!(
        kw_tok.text(src),
        "let" | "async" | "interface" | "type" | "declare" | "abstract"
    );
    if is_decl_start {
        return Ok(Some((
            q,
            kw_tok.start,
            preserve_newlines(&src[tokens[export_idx].start..kw_tok.start]),
        )));
    }

    Ok(None)
}

/// Rewrites `NS.member` -> `member` (for `import * as NS`) and `Alias` -> `Orig`
/// (for `import { Orig as Alias }`) inside a single module using the formal
/// [`crate::engine::compiler::lexer::Lexer`] token stream.
fn apply_module_aliases(
    src: &str,
    namespace_imports: &FxHashSet<String>,
    ident_aliases: &FxHashMap<String, String>,
) -> Result<String, String> {
    if namespace_imports.is_empty() && ident_aliases.is_empty() {
        return Ok(src.to_owned());
    }
    let tokens = tokenize_ui(src)?;
    let mut out = String::with_capacity(src.len());
    let mut cursor = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.kind == UiTokKind::Ident {
            let word = tok.text(src);
            let prev_kind = i.checked_sub(1).map(|p| tokens[p].kind);
            let is_member_prop = matches!(
                prev_kind,
                Some(UiTokKind::Punct(
                    Punctuator::Dot | Punctuator::OptionalChain
                ))
            );

            if !is_member_prop {
                // `NS.member` -> `member`
                if namespace_imports.contains(word)
                    && i + 2 < tokens.len()
                    && tokens[i + 1].is_punct(Punctuator::Dot)
                    && tokens[i + 2].is_ident_or_kw()
                {
                    if tok.start > cursor {
                        out.push_str(&src[cursor..tok.start]);
                    }
                    cursor = tokens[i + 2].start;
                    i += 2;
                    continue;
                }

                // `Alias` -> `Orig`
                if let Some(orig) = ident_aliases.get(word) {
                    let next_kind = tokens.get(i + 1).map(|t| t.kind);
                    let is_explicit_obj_key =
                        matches!(
                            prev_kind,
                            Some(UiTokKind::Punct(Punctuator::LeftBrace | Punctuator::Comma))
                        ) && matches!(next_kind, Some(UiTokKind::Punct(Punctuator::Colon)));
                    // Skip destructuring binding targets (`const { Alias } = ...`) or declaration names (`function Alias(...)`, `const Alias = ...`)
                    let is_decl_name = matches!(
                        prev_kind,
                        Some(UiTokKind::Keyword(
                            Keyword::Const | Keyword::Var | Keyword::Function | Keyword::Class
                        ))
                    ) || i
                        .checked_sub(1)
                        .is_some_and(|p| tokens[p].is_word(src, "let"));
                    if !is_explicit_obj_key && !is_decl_name {
                        let is_shorthand_prop = matches!(
                            prev_kind,
                            Some(UiTokKind::Punct(Punctuator::LeftBrace | Punctuator::Comma))
                        ) && matches!(
                            next_kind,
                            Some(UiTokKind::Punct(Punctuator::Comma | Punctuator::RightBrace))
                        );
                        // Check if this `{ Alias }` is a destructuring pattern (followed by `=`) rather than an object literal!
                        let is_destructuring_brace =
                            is_shorthand_prop && is_inside_destructuring_pattern(&tokens, i);
                        if !is_destructuring_brace {
                            if tok.start > cursor {
                                out.push_str(&src[cursor..tok.start]);
                            }
                            if is_shorthand_prop {
                                out.push_str(word);
                                out.push_str(": ");
                                out.push_str(orig);
                            } else {
                                out.push_str(orig);
                            }
                            cursor = tok.end;
                            i += 1;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }

    if cursor < src.len() {
        out.push_str(&src[cursor..]);
    }
    Ok(out)
}

fn is_inside_destructuring_pattern(tokens: &[UiToken], idx: usize) -> bool {
    let mut depth = 0usize;
    let mut j = idx;
    while j > 0 {
        j -= 1;
        if tokens[j].is_punct(Punctuator::RightBrace) {
            depth += 1;
        } else if tokens[j].is_punct(Punctuator::LeftBrace) {
            if depth == 0 {
                return j.checked_sub(1).is_some_and(|p| {
                    matches!(
                        tokens[p].kind,
                        UiTokKind::Keyword(Keyword::Const | Keyword::Var)
                    ) || matches!(tokens[p].kind, UiTokKind::Ident)
                        && (tokens[p].end.saturating_sub(tokens[p].start) == 3)
                });
            }
            depth -= 1;
        }
    }
    false
}

#[cfg(test)]
mod tests;
