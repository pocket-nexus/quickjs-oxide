//! Integration tests for Perceus-UI style compilation and image bundling under `--features ui`.
#![cfg(feature = "ui")]

use quickjs_oxide::engine::api::image::{compile_script_image, is_script_image};
use quickjs_oxide::{CompileOptions, Runtime, Value};

#[test]
fn ui_feature_compiles_theme_typescript_module_and_oxbc_image() {
    // Ensure the public `engine::api::ui` boundary exists under `--features ui`
    // and that compile-time TypeScript theme evaluation works end-to-end through the crate root.
    let _ = std::stringify!(quickjs_oxide::engine::api::ui);

    let runtime = Runtime::new();
    let ctx = runtime.context();
    let define_fn = ctx.eval("(t) => t").unwrap();
    ctx.define_module("perceus-ui", vec![("defineTheme".to_owned(), define_fn)])
        .unwrap();

    let theme_module = ctx
        .compile_module_bytes_with_options(
            br##"
                import { defineTheme } from "perceus-ui";
                interface AppTheme { primary: string; stepPx: number }
                const t: AppTheme = defineTheme({ primary: "#6366f1", stepPx: 4 });
                globalThis.__themeStep = t.stepPx;
            "##,
            &CompileOptions::new("theme.ts"),
        )
        .unwrap();
    ctx.execute_module(&theme_module).unwrap();
    while runtime.run_pending_job().unwrap().executed() {}
    assert_eq!(ctx.eval("globalThis.__themeStep").unwrap(), Value::Int(4));

    let image = compile_script_image(b"globalThis.__ok = 42;", "bundle.js").unwrap();
    assert!(is_script_image(&image));
    assert_eq!(&image[..4], b"OXBC");
}
