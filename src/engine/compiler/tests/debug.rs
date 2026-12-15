use super::*;
use crate::engine::test_support::test_context;

#[test]
fn root_and_ordinary_function_names_stay_distinct() {
    let (runtime, context) = test_context();
    let root = context.compile("(function(){ return 1; })").unwrap();
    let child = runtime.test_child_function_bytecode(&root, 0).unwrap();

    assert_eq!(
        runtime.test_function_name(&root).unwrap(),
        Some(JsString::from_static("<eval>"))
    );
    assert_eq!(runtime.test_function_name(&child).unwrap(), None);
    assert_eq!(
        runtime.test_function_debug_location(&root, None).unwrap(),
        Some((
            JsString::from_static(super::DEFAULT_EVAL_FILENAME),
            crate::source::LineColumn::new(0, 0)
        ))
    );
}

#[test]
fn runtime_strip_mode_controls_debug_payload() {
    let (runtime, context) = test_context();

    runtime
        .set_debug_info_mode(DebugInfoMode::StripSource)
        .expect("set runtime configuration");
    let root = context
        .compile_with_filename("(function(){})", "strip-source-unique.js")
        .unwrap();
    let child = runtime.test_child_function_bytecode(&root, 0).unwrap();
    assert_eq!(
        runtime.test_function_debug_location(&child, None).unwrap(),
        Some((
            JsString::from_static("strip-source-unique.js"),
            crate::source::LineColumn::new(0, 1),
        ))
    );
    assert_eq!(runtime.test_function_debug_source(&child).unwrap(), None);

    runtime
        .set_debug_info_mode(DebugInfoMode::StripDebug)
        .expect("set runtime configuration");
    let root = context
        .compile_with_filename("(function(){})", "strip-debug-unique.js")
        .unwrap();
    let child = runtime.test_child_function_bytecode(&root, 0).unwrap();
    assert_eq!(
        runtime.test_function_debug_location(&child, None).unwrap(),
        None
    );
    assert_eq!(runtime.test_function_debug_source(&child).unwrap(), None);
}
