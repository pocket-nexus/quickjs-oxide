use super::*;

#[test]
fn raw_module_and_script_source_length_guard_matches_quickjs_signed_debug_limit() {
    // Both explicitly sized compiler entry points call this shared guard before
    // constructing a SourceText carrier.
    assert_eq!(validate_source_length(i32::MAX as usize), Ok(()));

    let error = validate_source_length(i32::MAX as usize + 1).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::JsInternal);
    assert_eq!(
        error.message(),
        "source is too large for QuickJS debug metadata"
    );
}
