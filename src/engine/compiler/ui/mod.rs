//! Native Perceus-UI v4 (Composable FBIP Elm + Declarative TSX + Tailwind) compiler.
//!
//! Lowers multi-module `.ts` / `.tsx` applications directly inside `quickjs-oxide`:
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
mod scan;
mod styles;
mod ts_strip;

use std::path::{Path, PathBuf};

use oxide_core::{FxHashMap, FxHashSet};

use self::elm::{ElmRegistry, inject_elm_app_steppers};
use self::jsx::{ComponentParamAnalysis, transform_module_ui};
use self::scan::{
    find_matching_delim, is_ident_continue, is_ident_start, is_valid_ident, scan_interfaces,
    skip_string_or_comment, unquote_string_literal,
};
use self::styles::StyleTable;
use self::ts_strip::strip_typescript_types;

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
    /// Strip TypeScript type annotations after UI lowering (for plain-JS ablation).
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
    for (_, stripped_src) in &ordered_modules {
        scan_interfaces(stripped_src, &mut elm.interfaces)?;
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
        strip_typescript_types(&with_steppers)?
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
        scan::normalize_raw_jsx_text(&raw_src).map_err(|e| format!("{canon_key}: {e}"))?;
    let stripped = strip_imports_and_exports_with_deps(&normalized_src)?;
    for dep_spec in &stripped.dependencies {
        collect_modules_dfs(&canon_key, dep_spec, loader, visiting, visited, ordered)?;
    }

    visiting.remove(&canon_key);
    visited.insert(canon_key.clone());

    let rewritten = apply_module_aliases(
        &stripped.code,
        &stripped.namespace_imports,
        &stripped.ident_aliases,
    )?;
    ordered.push((canon_key, rewritten));
    Ok(())
}

fn resolve_fs_specifier(
    importer_file: &Path,
    specifier: &str,
    runtime_override: Option<&Path>,
) -> Result<PathBuf, String> {
    if specifier == "perceus-ui" || specifier == "@perceus/ui" {
        if let Some(rt) = runtime_override {
            return Ok(rt.to_path_buf());
        }
        if let Some(found) = find_perceus_ui_entry(importer_file.parent()) {
            return Ok(found);
        }
        if let Ok(cwd) = std::env::current_dir()
            && let Some(found) = find_perceus_ui_entry(Some(&cwd))
        {
            return Ok(found);
        }
        return Err(format!(
            "unable to locate `perceus-ui` runtime from `{}`; pass `--runtime` or place under `packages/perceus-ui/src/index.ts`",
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
    for index_name in ["index.ts", "index.tsx", "index.js"] {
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
        dir = dir.parent()?;
    }
}

struct StrippedModule {
    code: String,
    dependencies: Vec<String>,
    namespace_imports: FxHashSet<String>,
    ident_aliases: FxHashMap<String, String>,
}

fn strip_imports_and_exports_with_deps(src: &str) -> Result<StrippedModule, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut dependencies = Vec::new();
    let mut seen_deps = FxHashSet::default();
    let mut namespace_imports = FxHashSet::default();
    let mut ident_aliases = FxHashMap::default();

    let mut p = 0usize;
    let mut brace_depth = 0usize;

    while p < len {
        let next = skip_string_or_comment(src, p)?;
        if next != p {
            out.push_str(&src[p..next]);
            p = next;
            continue;
        }
        let b = bytes[p];
        if b == b'{' {
            brace_depth += 1;
            out.push('{');
            p += 1;
            continue;
        }
        if b == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            out.push('}');
            p += 1;
            continue;
        }

        if brace_depth == 0 {
            let prev = if p > 0 { bytes[p - 1] } else { b'\n' };
            if !is_ident_continue(prev) {
                // Top-level `import ...`
                if src[p..].starts_with("import")
                    && bytes.get(p + "import".len()).is_some_and(|c| {
                        c.is_ascii_whitespace()
                            || *c == b'"'
                            || *c == b'\''
                            || *c == b'{'
                            || *c == b'*'
                    })
                {
                    let after_kw = src[p + "import".len()..].trim_start();
                    // Ignore `import.meta` and dynamic `import(...)`
                    if !after_kw.starts_with('.') && !after_kw.starts_with('(') {
                        let end = parse_import_statement(
                            src,
                            p,
                            &mut dependencies,
                            &mut seen_deps,
                            &mut namespace_imports,
                            &mut ident_aliases,
                        )?;
                        p = end;
                        continue;
                    }
                }

                // Top-level `export ...`
                if src[p..].starts_with("export")
                    && bytes
                        .get(p + "export".len())
                        .is_some_and(|c| c.is_ascii_whitespace() || *c == b'{' || *c == b'*')
                    && let Some((end, replacement)) =
                        parse_export_statement(src, p, &mut dependencies, &mut seen_deps)?
                {
                    out.push_str(&replacement);
                    p = end;
                    continue;
                }
            }
        }

        let ch = src[p..].chars().next().unwrap();
        out.push(ch);
        p += ch.len_utf8();
    }

    Ok(StrippedModule {
        code: out,
        dependencies,
        namespace_imports,
        ident_aliases,
    })
}

fn parse_import_statement(
    src: &str,
    start: usize,
    dependencies: &mut Vec<String>,
    seen_deps: &mut FxHashSet<String>,
    namespace_imports: &mut FxHashSet<String>,
    ident_aliases: &mut FxHashMap<String, String>,
) -> Result<usize, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut q = start + "import".len();
    while q < len && bytes[q].is_ascii_whitespace() {
        q += 1;
    }

    // Side-effect import: `import "./foo";`
    if q < len && (bytes[q] == b'"' || bytes[q] == b'\'') {
        let str_end = skip_string_or_comment(src, q)?;
        let spec = unquote_string_literal(&src[q..str_end])?;
        if seen_deps.insert(spec.clone()) {
            dependencies.push(spec);
        }
        let mut end = str_end;
        while end < len && (bytes[end] == b' ' || bytes[end] == b'\t') {
            end += 1;
        }
        if end < len && bytes[end] == b';' {
            end += 1;
        }
        return Ok(end);
    }

    // Scan until `from "..."` outside `{ ... }`
    let clause_start = q;
    let mut spec_lit_range: Option<(usize, usize)> = None;
    while q < len {
        if bytes[q] == b'{' {
            q = find_matching_delim(src, q, b'{', b'}')? + 1;
            continue;
        }
        let next = skip_string_or_comment(src, q)?;
        if next != q {
            q = next;
            continue;
        }
        let prev = if q > 0 { bytes[q - 1] } else { b' ' };
        if !is_ident_continue(prev)
            && src[q..].starts_with("from")
            && bytes
                .get(q + 4)
                .is_some_and(|c| c.is_ascii_whitespace() || *c == b'"' || *c == b'\'')
        {
            let clause = src[clause_start..q].trim();
            record_import_clause_bindings(clause, namespace_imports, ident_aliases)?;
            let mut s = q + 4;
            while s < len && bytes[s].is_ascii_whitespace() {
                s += 1;
            }
            if s < len && (bytes[s] == b'"' || bytes[s] == b'\'') {
                let s_end = skip_string_or_comment(src, s)?;
                spec_lit_range = Some((s, s_end));
                q = s_end;
                break;
            }
        }
        q += 1;
    }

    let Some((s_start, s_end)) = spec_lit_range else {
        return Err(format!("malformed `import` statement at byte {start}"));
    };
    let spec = unquote_string_literal(&src[s_start..s_end])?;
    if seen_deps.insert(spec.clone()) {
        dependencies.push(spec);
    }
    while q < len && (bytes[q] == b' ' || bytes[q] == b'\t') {
        q += 1;
    }
    if q < len && bytes[q] == b';' {
        q += 1;
    }
    Ok(q)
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

fn parse_export_statement(
    src: &str,
    start: usize,
    dependencies: &mut Vec<String>,
    seen_deps: &mut FxHashSet<String>,
) -> Result<Option<(usize, String)>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut q = start + "export".len();
    while q < len && bytes[q].is_ascii_whitespace() {
        q += 1;
    }
    if q >= len {
        return Ok(None);
    }

    // 1. `export * [as NS] from "spec";`
    if bytes[q] == b'*' {
        let mut s = q + 1;
        while s < len {
            let next = skip_string_or_comment(src, s)?;
            if next != s {
                s = next;
                continue;
            }
            if !is_ident_continue(bytes[s - 1])
                && src[s..].starts_with("from")
                && bytes
                    .get(s + 4)
                    .is_some_and(|c| c.is_ascii_whitespace() || *c == b'"' || *c == b'\'')
            {
                let mut lit = s + 4;
                while lit < len && bytes[lit].is_ascii_whitespace() {
                    lit += 1;
                }
                if lit < len && (bytes[lit] == b'"' || bytes[lit] == b'\'') {
                    let lit_end = skip_string_or_comment(src, lit)?;
                    let spec = unquote_string_literal(&src[lit..lit_end])?;
                    if seen_deps.insert(spec.clone()) {
                        dependencies.push(spec);
                    }
                    let mut end = lit_end;
                    while end < len && (bytes[end] == b' ' || bytes[end] == b'\t') {
                        end += 1;
                    }
                    if end < len && bytes[end] == b';' {
                        end += 1;
                    }
                    return Ok(Some((end, String::new())));
                }
            }
            s += 1;
        }
    }

    // 2. `export [type] { ... } [from "spec"];`
    let mut is_type_export = false;
    let mut brace_q = q;
    if src[q..].starts_with("type")
        && bytes
            .get(q + 4)
            .is_some_and(|c| c.is_ascii_whitespace() || *c == b'{')
    {
        let mut after_t = q + 4;
        while after_t < len && bytes[after_t].is_ascii_whitespace() {
            after_t += 1;
        }
        if after_t < len && bytes[after_t] == b'{' {
            is_type_export = true;
            brace_q = after_t;
        }
    }
    if brace_q < len && bytes[brace_q] == b'{' {
        let close_b = find_matching_delim(src, brace_q, b'{', b'}')?;
        let inner = &src[brace_q + 1..close_b];
        let mut after_b = close_b + 1;
        while after_b < len && bytes[after_b].is_ascii_whitespace() {
            after_b += 1;
        }
        if src[after_b..].starts_with("from")
            && bytes
                .get(after_b + 4)
                .is_some_and(|c| c.is_ascii_whitespace() || *c == b'"' || *c == b'\'')
        {
            let mut lit = after_b + 4;
            while lit < len && bytes[lit].is_ascii_whitespace() {
                lit += 1;
            }
            if lit < len && (bytes[lit] == b'"' || bytes[lit] == b'\'') {
                let lit_end = skip_string_or_comment(src, lit)?;
                let spec = unquote_string_literal(&src[lit..lit_end])?;
                if seen_deps.insert(spec.clone()) {
                    dependencies.push(spec);
                }
                let mut end = lit_end;
                while end < len && (bytes[end] == b' ' || bytes[end] == b'\t') {
                    end += 1;
                }
                if end < len && bytes[end] == b';' {
                    end += 1;
                }
                return Ok(Some((end, String::new())));
            }
        }
        // Local `export { a, b as c };`
        let mut alias_consts = String::new();
        if !is_type_export {
            for raw_item in inner.split(',') {
                let item = raw_item.trim();
                if let Some((orig, alias)) = split_as_alias(item)
                    && orig != alias
                    && is_valid_ident(orig)
                    && is_valid_ident(alias)
                {
                    alias_consts.push_str(&format!("const {alias} = {orig};\n"));
                }
            }
        }
        let mut end = close_b + 1;
        while end < len && (bytes[end] == b' ' || bytes[end] == b'\t') {
            end += 1;
        }
        if end < len && bytes[end] == b';' {
            end += 1;
        }
        return Ok(Some((end, alias_consts)));
    }

    // 3. `export default function ...` / `export default class ...`
    if src[q..].starts_with("default")
        && bytes
            .get(q + "default".len())
            .is_some_and(|c| c.is_ascii_whitespace())
    {
        let mut after_def = q + "default".len();
        while after_def < len && bytes[after_def].is_ascii_whitespace() {
            after_def += 1;
        }
        if src[after_def..].starts_with("function") || src[after_def..].starts_with("class") {
            return Ok(Some((after_def, String::new())));
        }
    }

    // 4. `export const|let|var|function|async|class|interface|type|enum ...` -> strip `export `
    for kw in [
        "const",
        "let",
        "var",
        "function",
        "async",
        "class",
        "interface",
        "type",
        "enum",
    ] {
        if src[q..].starts_with(kw)
            && bytes
                .get(q + kw.len())
                .is_some_and(|c| !is_ident_continue(*c))
        {
            return Ok(Some((q, String::new())));
        }
    }

    Ok(None)
}

/// Rewrites `NS.member` -> `member` (for `import * as NS`) and `Alias` -> `Orig`
/// (for `import { Orig as Alias }`) inside a single module, skipping strings and comments.
fn apply_module_aliases(
    src: &str,
    namespace_imports: &FxHashSet<String>,
    ident_aliases: &FxHashMap<String, String>,
) -> Result<String, String> {
    if namespace_imports.is_empty() && ident_aliases.is_empty() {
        return Ok(src.to_owned());
    }
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut p = 0usize;

    while p < len {
        // Handle template literal `${...}` expressions recursively
        if bytes[p] == b'`' {
            out.push('`');
            p += 1;
            while p < len && bytes[p] != b'`' {
                if bytes[p] == b'\\' {
                    let next = (p + 2).min(len);
                    out.push_str(&src[p..next]);
                    p = next;
                    continue;
                }
                if bytes[p] == b'$' && p + 1 < len && bytes[p + 1] == b'{' {
                    let close = find_matching_delim(src, p + 1, b'{', b'}')?;
                    let inner =
                        apply_module_aliases(&src[p + 2..close], namespace_imports, ident_aliases)?;
                    out.push_str("${");
                    out.push_str(&inner);
                    out.push('}');
                    p = close + 1;
                    continue;
                }
                let ch = src[p..].chars().next().unwrap();
                out.push(ch);
                p += ch.len_utf8();
            }
            if p < len {
                out.push('`');
                p += 1;
            }
            continue;
        }

        let next = skip_string_or_comment(src, p)?;
        if next != p {
            out.push_str(&src[p..next]);
            p = next;
            continue;
        }

        if is_ident_start(bytes[p]) {
            let prev_non_ws = src[..p].trim_end().as_bytes().last().copied().unwrap_or(0);
            let mut end = p + 1;
            while end < len && is_ident_continue(bytes[end]) {
                end += 1;
            }
            let word = &src[p..end];
            if prev_non_ws != b'.' {
                // `NS.member` -> `member`
                if namespace_imports.contains(word) {
                    let mut dot = end;
                    while dot < len && bytes[dot].is_ascii_whitespace() {
                        dot += 1;
                    }
                    if dot < len && bytes[dot] == b'.' {
                        let mut mem = dot + 1;
                        while mem < len && bytes[mem].is_ascii_whitespace() {
                            mem += 1;
                        }
                        if mem < len && is_ident_start(bytes[mem]) {
                            p = mem;
                            continue;
                        }
                    }
                }
                // `Alias` -> `Orig` (unless `{ Alias: val }` object property key; expand shorthand `{ Alias }` -> `{ Alias: Orig }`!)
                if let Some(orig) = ident_aliases.get(word) {
                    let after_trimmed = src[end..].trim_start();
                    let is_explicit_obj_key = (prev_non_ws == b'{' || prev_non_ws == b',')
                        && after_trimmed.starts_with(':')
                        && !after_trimmed.starts_with("::");
                    if !is_explicit_obj_key {
                        let is_shorthand_prop = (prev_non_ws == b'{' || prev_non_ws == b',')
                            && (after_trimmed.starts_with(',') || after_trimmed.starts_with('}'));
                        if is_shorthand_prop {
                            out.push_str(word);
                            out.push_str(": ");
                            out.push_str(orig);
                        } else {
                            out.push_str(orig);
                        }
                        p = end;
                        continue;
                    }
                }
            }
            out.push_str(word);
            p = end;
            continue;
        }

        let ch = src[p..].chars().next().unwrap();
        out.push(ch);
        p += ch.len_utf8();
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
