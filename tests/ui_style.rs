#![cfg(feature = "ui")]
//! Integration tests for Perceus-UI revised `D11` class-name numbering, `styles.json`
//! source-position emission, and optional PocketJS vocabulary allowlist checking.

use std::collections::BTreeMap;
use std::path::PathBuf;

use quickjs_oxide::engine::api::ui::{
    StyleVocabulary, UiBuildOptions, UiCheckOptions, build_ui_entry, check_ui_entry,
    inspect_styles_json,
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
