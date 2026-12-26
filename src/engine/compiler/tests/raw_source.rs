use super::*;

#[test]
fn raw_module_and_script_source_length_guard_matches_quickjs_signed_debug_limit() {
    assert_eq!(validate_source_length(i32::MAX as usize), Ok(()));

    let error = validate_source_length(i32::MAX as usize + 1).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::JsInternal);
    assert_eq!(
        error.message(),
        "source is too large for QuickJS debug metadata"
    );
}

#[test]
fn raw_module_wtf8_surrogate_preserves_debug_source_and_definition_column() {
    let raw = b"/*\xed\xa0\x80*/export function f(){return '\xed\xa0\x80';}";
    let (runtime, root) = lower_module_unit(raw, "raw-module.mjs", DebugInfoMode::Full).unwrap();
    let child_id = runtime.code().get(root).children[0];
    let child = runtime.code().get(child_id);

    // 1-based definition (line 1, column 13) == 0-based (0, 12).
    assert_eq!(child.definition(), Some((1, 13)));
    assert_eq!(
        child.source(),
        Some(b"function f(){return '\xed\xa0\x80';}".as_slice())
    );
}

#[test]
fn raw_module_accepts_malformed_bytes_inside_comments() {
    let (tree, tables) = compile_raw_module_for_test(
        b"/*\x80X*/export const answer = 42;",
        JsString::from_static("raw-comment.mjs"),
    )
    .unwrap();

    assert_eq!(tables.exports.len(), 1);
    assert_eq!(tables.exports[0].export_name.to_utf8_lossy(), "answer");
    assert!(tree.func(0).blocks.iter().any(|b| {
        b.ops
            .iter()
            .any(|insn| matches!(insn.op, HirOp::ConstInt(42)))
    }));
}

#[test]
fn raw_module_malformed_token_reports_authored_byte_span() {
    let raw = b"export const bad = \x80;";
    let error = compile_raw_module_for_test(raw, JsString::from_static("raw-token.mjs"))
        .map(|_| ())
        .unwrap_err();
    let span = error.span().expect("malformed token source span");
    let raw_offset = raw.iter().position(|byte| *byte == 0x80).unwrap();

    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "unexpected character");
    assert_eq!(span.start.byte_offset, raw_offset);
    assert_eq!(span.end.byte_offset, raw_offset + 1);
    assert_eq!((span.start.line, span.start.column), (1, 20));
}

#[test]
fn raw_script_debug_uses_authored_bytes_for_columns_and_function_source() {
    for (raw, expected_zero_based_col) in [
        (b"/*\xf0\x9f\x98\x80*/function f(){}".as_slice(), 5_u32),
        (b"/*\xed\xa0\xbd\xed\xb8\x80*/function f(){}", 6),
    ] {
        let (runtime, root) = lower_script_unit(raw, "raw.js", DebugInfoMode::Full).unwrap();
        let child_id = runtime.code().get(root).children[0];
        let child = runtime.code().get(child_id);
        assert_eq!(
            child.definition(),
            Some((1, expected_zero_based_col + 1)),
            "{raw:02x?}"
        );
    }

    let raw =
        b"function f(){\xef\xbb\xbf/*\x80X*/return '\0\xed\xa0\xbd\xed\xb8\x80\xed\xa0\x80';}";
    let (runtime, root) = lower_script_unit(raw, "raw.js", DebugInfoMode::Full).unwrap();
    let child_id = runtime.code().get(root).children[0];
    let child = runtime.code().get(child_id);
    assert_eq!(child.source(), Some(raw.as_slice()));
}

#[test]
fn raw_script_rejects_malformed_bytes_in_regexp_before_value_conversion() {
    for raw in [b"/\x80/;".as_slice(), b"/a\\\x80/;", b"/a/\x80;"] {
        let source = SourceText::try_from_raw_bytes(raw).unwrap();
        let error = compile_script_hir(&source, "raw-regexp.js")
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Syntax, "{raw:02x?}");
        assert_eq!(error.message(), "invalid UTF-8 sequence", "{raw:02x?}");
        assert!(source.invalid_byte_at(error.span().unwrap().start.byte_offset));
    }
}

#[test]
fn raw_script_malformed_diagnostics_match_quickjs_context_and_location() {
    for (raw, expected_message, expected_offset) in [
        (b"void \x80;".as_slice(), "unexpected character", 5_usize),
        (b"void '\x80';", "invalid UTF-8 sequence", 5),
        (b"void '\\\x80';", "invalid UTF-8 sequence", 5),
        (
            b"void '\\x\x80';",
            "malformed escape sequence in string literal",
            6,
        ),
        (
            b"void '\\u\x80';",
            "malformed escape sequence in string literal",
            6,
        ),
        (
            b"void '\\u{\x80}';",
            "malformed escape sequence in string literal",
            6,
        ),
        (b"void `\x80`;", "invalid UTF-8 sequence", 6),
        (b"void `\\u\x80`;", "invalid UTF-8 sequence", 8),
        (b"void /\x80/;", "invalid UTF-8 sequence", 6),
        (b"var a\\u\x80;", "expecting ';'", 5),
    ] {
        let error = compile_raw_script_for_test(raw, "raw-diagnostic.js")
            .map(|_| ())
            .unwrap_err();
        let location = error.span().unwrap().start;
        assert_eq!(error.kind(), ErrorKind::Syntax, "{raw:02x?}");
        assert_eq!(error.message(), expected_message, "{raw:02x?}");
        assert_eq!(location.byte_offset, expected_offset, "{raw:02x?}");
        assert_eq!(
            (location.line, location.column),
            (1, expected_offset as u32 + 1)
        );
    }
}

#[test]
fn raw_script_nul_token_uses_quickjs_empty_spelling() {
    let error = compile_raw_script_for_test(b"void \0;", "raw-nul.js")
        .map(|_| ())
        .unwrap_err();
    let location = error.span().unwrap().start;

    assert_eq!(error.kind(), ErrorKind::Syntax);
    assert_eq!(error.message(), "unexpected token in expression: ''");
    assert_eq!(location.byte_offset, 5);
    assert_eq!((location.line, location.column), (1, 6));
}

#[test]
fn raw_script_error_columns_scan_authored_comment_bytes() {
    for (raw, expected_column) in [
        (b"/*\x80*/@".as_slice(), 5_u32),
        (b"/*\xff*/@", 6),
        (b"/*\xc0\x80*/@", 6),
        (b"/*\xe2\x82*/@", 6),
        (b"/*\xf4\x90\x80\x80*/@", 6),
        (b"/*\xf8\x88\x80\x80\x80*/@", 6),
        (b"/*\xed\xa0\xbd*/@", 6),
        (b"/*\xed\xa0\xbd\xed\xb8\x80*/@", 7),
        (b"/*\xf0\x9f\x98\x80*/@", 6),
    ] {
        let error = compile_raw_script_for_test(raw, "raw-column.js")
            .map(|_| ())
            .unwrap_err();
        let location = error.span().unwrap().start;
        assert_eq!(error.kind(), ErrorKind::Syntax, "{raw:02x?}");
        assert_eq!(location.byte_offset, raw.len() - 1, "{raw:02x?}");
        assert_eq!((location.line, location.column), (1, expected_column));
    }
}
