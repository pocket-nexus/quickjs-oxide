#![cfg(feature = "ui")]
//! Integration tests for Perceus-UI revised `D11` class-name numbering, `styles.json`
//! source-position emission, and optional PocketJS vocabulary allowlist checking.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use quickjs_oxide::engine::api::ui::{
    StyleVocabulary, UiBuildOptions, UiCheckOptions, UiDiagnosticKind, build_ui_entry,
    check_ui_entry, inspect_styles_json, ui_host,
};

#[test]
fn class_numbering_emits_styles_json_without_translating_or_packing() {
    let entry = PathBuf::from("/virtual/d11_app.tsx");
    let mut vfs = BTreeMap::new();
    vfs.insert(
        entry.clone(),
        r#"import { defineApp, tx, cx, type Draft, type Focus } from "perceus-ui";
interface Model { active: boolean; }
function init(): Model { return { active: false }; }
const toggle = tx((m: Draft<Model>) => { m.active = !m.active; });
function App(m: Focus<Model>) {
  return (
    <View class="p-4 flex bg-slate-900">
      <Text class="bg-slate-900 flex p-4" onPress={() => toggle(m)}>Same</Text>
      <Text class={cx("text-white", m.active && "focus:bg-blue-600")}>Btn</Text>
    </View>
  );
}
export default defineApp({ init, view: App });
"#
        .to_owned(),
    );

    let opts = UiBuildOptions {
        check: UiCheckOptions {
            virtual_files: Some(vfs),
            strict_mode: true,
            ..UiCheckOptions::default()
        },
        ..UiBuildOptions::default()
    };
    let products = build_ui_entry(&entry, &opts).expect("strict build succeeds without vocabulary");
    let summary = inspect_styles_json(&products.styles_json).expect("valid styles.json");
    assert_eq!(summary.version, 1);
    // "bg-slate-900 flex p-4" (deduplicated), "text-white", "focus:bg-blue-600 text-white"
    assert_eq!(summary.entry_count, 3);
    assert!(
        products
            .styles_json
            .contains("\"classes\":\"bg-slate-900 flex p-4\"")
    );
    assert!(products.styles_json.contains("/virtual/d11_app.tsx"));
    assert!(products.styles_json.contains("\"locations\":["));
}

#[test]
fn optional_vocabulary_checks_unknown_classes_at_check_time_without_semantics() {
    let entry = PathBuf::from("/virtual/vocab_app.tsx");
    let mut vfs = BTreeMap::new();
    vfs.insert(
        entry.clone(),
        r#"import { defineApp, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 0 }; }
function App(m: Focus<Model>) {
  return (
    <View class="flex itms-center w-[120px] hover:bg-slate-700">
      <Text>{`${m.n}`}</Text>
    </View>
  );
}
export default defineApp({ init, view: App });
"#
        .to_owned(),
    );

    // Without vocabulary: only `hover:` (`PUI501`) is reported; unknown class name is deferred to PocketJS's tool.
    let diags_no_vocab = check_ui_entry(
        &entry,
        &UiCheckOptions {
            virtual_files: Some(vfs.clone()),
            strict_mode: false,
            ..UiCheckOptions::default()
        },
    );
    assert!(diags_no_vocab.iter().any(|d| d.code == "PUI501"));
    assert!(!diags_no_vocab.iter().any(|d| d.code == "PUI503"));

    // With PocketJS vocabulary allowlist: both `hover:` (`PUI501`) and `itms-center` (`PUI503` -> `items-center`) are reported,
    // while `w-[120px]` passes via `arbitraryPrefixes`.
    let vocab = StyleVocabulary::parse(
        r#"{"classes":["flex","items-center","bg-slate-700"],"arbitraryPrefixes":["w-"]}"#,
    )
    .expect("parse vocab");
    let diags_with_vocab = check_ui_entry(
        &entry,
        &UiCheckOptions {
            virtual_files: Some(vfs),
            strict_mode: false,
            style_vocabulary: Some(vocab),
            ..UiCheckOptions::default()
        },
    );
    assert!(diags_with_vocab.iter().any(|d| d.code == "PUI501"));
    let pui503 = diags_with_vocab
        .iter()
        .find(|d| d.code == "PUI503")
        .expect("expected PUI503 with vocabulary");
    assert!(
        pui503.suggestion.contains("items-center"),
        "expected closest suggestion `items-center`, got: {}",
        pui503.suggestion
    );
}

fn parse_ts_prop_id_table(src: &str) -> BTreeMap<String, i32> {
    let start = src
        .find("export const PROP_ID")
        .expect("PROP_ID declaration in node_tree.ts");
    let brace_open = src[start..].find('{').expect("opening brace") + start + 1;
    let brace_close = src[brace_open..].find('}').expect("closing brace") + brace_open;
    let mut map = BTreeMap::new();
    for line in src[brace_open..brace_close].lines() {
        let trimmed = line.split("//").next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed.trim_end_matches(',');
        let (k, v) = cleaned
            .split_once(':')
            .unwrap_or_else(|| panic!("malformed PROP_ID entry: `{trimmed}`"));
        let id: i32 = v
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("bad PROP_ID int `{v}` for `{k}`: {e}"));
        assert!(
            map.insert(k.trim().to_owned(), id).is_none(),
            "duplicate key `{k}` in node_tree.ts PROP_ID"
        );
    }
    map
}

fn parse_ts_style_props_interface(src: &str) -> BTreeSet<String> {
    let start = src
        .find("export interface StyleProps")
        .expect("StyleProps interface in types.ts");
    let brace_open = src[start..].find('{').expect("opening brace") + start + 1;
    let brace_close = src[brace_open..].find('}').expect("closing brace") + brace_open;
    let mut keys = BTreeSet::new();
    for line in src[brace_open..brace_close].lines() {
        let trimmed = line.split("//").next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        let rest = trimmed.strip_prefix("readonly ").unwrap_or(trimmed);
        let name = rest.split(&['?', ':'][..]).next().unwrap_or("").trim();
        assert!(!name.is_empty(), "empty field in StyleProps: `{trimmed}`");
        assert!(
            keys.insert(name.to_owned()),
            "duplicate field `{name}` in StyleProps"
        );
    }
    keys
}

fn screaming_snake_to_camel(s: &str) -> String {
    let mut out = String::new();
    for (idx, part) in s.split('_').enumerate() {
        let lower = part.to_ascii_lowercase();
        if idx == 0 {
            out.push_str(&lower);
        } else {
            let mut chars = lower.chars();
            if let Some(first) = chars.next() {
                out.push(first.to_ascii_uppercase());
                out.push_str(chars.as_str());
            }
        }
    }
    out
}

#[test]
fn protocol_contract_style_props_parity_and_forbid_silent_drops() {
    // 1. Canonical Rust `HOST_STYLE_PROPS` uniqueness & bounds
    let mut rust_map = BTreeMap::new();
    let mut seen_ids = BTreeSet::new();
    for &(name, id) in ui_host::HOST_STYLE_PROPS {
        assert!(
            rust_map.insert(name.to_owned(), id).is_none(),
            "duplicate property `{name}` in HOST_STYLE_PROPS"
        );
        assert!(
            seen_ids.insert(id),
            "duplicate property id `{id}` in HOST_STYLE_PROPS"
        );
        assert_eq!(ui_host::host_style_prop_id(name), Some(id));
    }
    // Spot-check critical transform/arc props that previously drifted
    assert_eq!(ui_host::host_style_prop_id("originX"), Some(134));
    assert_eq!(ui_host::host_style_prop_id("originY"), Some(135));
    assert_eq!(ui_host::host_style_prop_id("arcStart"), Some(140));
    assert_eq!(ui_host::host_style_prop_id("arcSweep"), Some(141));
    assert_eq!(ui_host::host_style_prop_id("arcWidth"), Some(142));
    assert_eq!(ui_host::host_style_prop_id("skewX"), Some(143));

    // 2. 1:1 bidirectional contract check against `packages/perceus-ui/src/kernel/node_tree.ts` and `types.ts`
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let node_tree_src =
        std::fs::read_to_string(manifest_dir.join("packages/perceus-ui/src/kernel/node_tree.ts"))
            .expect("read node_tree.ts");
    let ts_prop_map = parse_ts_prop_id_table(&node_tree_src);
    assert_eq!(
        rust_map, ts_prop_map,
        "Rust `HOST_STYLE_PROPS` and TS `PROP_ID` drifted!"
    );

    let types_src = std::fs::read_to_string(manifest_dir.join("packages/perceus-ui/src/types.ts"))
        .expect("read types.ts");
    let ts_style_keys = parse_ts_style_props_interface(&types_src);
    let rust_keys: BTreeSet<String> = rust_map.keys().cloned().collect();
    assert_eq!(
        rust_keys, ts_style_keys,
        "Rust `HOST_STYLE_PROPS` keys and TS `StyleProps` interface drifted!"
    );

    // 3. When sibling PocketJS `engine/spec/src/lib.rs` is checked out locally, assert 1:1 parity with `pub mod prop`!
    let pocketjs_spec = PathBuf::from(
        "/Users/eric/projects/m5stack-firmware/third_party/pocketjs/engine/spec/src/lib.rs",
    );
    if let Ok(spec_src) = std::fs::read_to_string(&pocketjs_spec)
        && let Some(mod_start) = spec_src.find("pub mod prop {")
        && let Some(mod_len) = spec_src[mod_start..].find('}')
    {
        let mut pjs_map = BTreeMap::new();
        for line in spec_src[mod_start..mod_start + mod_len].lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("pub const ")
                && let Some((lhs, rhs)) = rest.split_once('=')
                && let Some((cname, _ty)) = lhs.split_once(':')
            {
                let id: i32 = rhs.trim().trim_end_matches(';').parse().expect("prop id");
                pjs_map.insert(screaming_snake_to_camel(cname.trim()), id);
            }
        }
        assert_eq!(
            rust_map, pjs_map,
            "Rust `HOST_STYLE_PROPS` drifted from PocketJS `engine/spec/src/lib.rs::prop`!"
        );
    }

    // 4. Forbid silent drops in BOTH permissive (`strict_mode: false`) AND strict (`strict_mode: true`) builds!
    let build_both = |src: &str, expect_code: &str, expect_hint: &str| {
        for strict_mode in [false, true] {
            let entry = PathBuf::from("/virtual/no_silent_drop.tsx");
            let mut vfs = BTreeMap::new();
            vfs.insert(entry.clone(), src.to_owned());
            let opts = UiBuildOptions {
                check: UiCheckOptions {
                    virtual_files: Some(vfs),
                    strict_mode,
                    ..UiCheckOptions::default()
                },
                ..UiBuildOptions::default()
            };
            let err = build_ui_entry(&entry, &opts).expect_err(&format!(
                "expected hard compile error `{expect_code}` (strict={strict_mode}), not silent drop!"
            ));
            let diag = err
                .iter()
                .find(|d| d.code == expect_code)
                .unwrap_or_else(|| {
                    panic!(
                        "expected diagnostic `{expect_code}` (strict={strict_mode}), got: {err:#?}"
                    )
                });
            assert_eq!(
                diag.kind,
                UiDiagnosticKind::Error,
                "`{expect_code}` must be an Error (not silently ignored in permissive mode): {diag:#?}"
            );
            if !expect_hint.is_empty() {
                assert!(
                    diag.suggestion.contains(expect_hint),
                    "expected suggestion containing `{expect_hint}`, got: {}",
                    diag.suggestion
                );
            }
        }
    };

    // Unknown style key typo -> PUI504 Error with closest suggestion `originX`
    build_both(
        r#"import { defineApp, View, type Focus } from "perceus-ui";
interface Model { a: number; }
function init(): Model { return { a: 0 }; }
function App(m: Focus<Model>) { return <View style={{ origX: -0.5, rotate: m.a }} />; }
export default defineApp({ init, view: App });
"#,
        "PUI504",
        "originX",
    );

    // Common CSS alias `backgroundColor` -> PUI504 Error suggesting `bgColor`
    build_both(
        r#"import { defineApp, View, type Focus } from "perceus-ui";
interface Model { c: number; }
function init(): Model { return { c: 0 }; }
function App(m: Focus<Model>) { return <View style={{ backgroundColor: m.c }} />; }
export default defineApp({ init, view: App });
"#,
        "PUI504",
        "bgColor",
    );

    // Non-object `style={expr}` -> PUI504 Error (never silently dropped)
    build_both(
        r#"import { defineApp, View, type Focus } from "perceus-ui";
interface Model { x: number; }
function init(): Model { return { x: 1 }; }
function makeStyle(n: number) { return { opacity: n }; }
function App(m: Focus<Model>) { return <View style={makeStyle(m.x)} />; }
export default defineApp({ init, view: App });
"#,
        "PUI504",
        "style={{",
    );

    // Unenumerable template-literal `class` inside a CHILD component -> PUI502 Error (NOT bypassed by prop-forward!)
    build_both(
        r#"import { defineApp, View, Text, type Focus } from "perceus-ui";
interface Model { n: number; }
function init(): Model { return { n: 4 }; }
function Child(props: { n: number }) {
  return <View class={`p-${props.n}`}><Text>x</Text></View>;
}
function App(m: Focus<Model>) { return <Child n={m.n} />; }
export default defineApp({ init, view: App });
"#,
        "PUI502",
        "style={{",
    );
}
