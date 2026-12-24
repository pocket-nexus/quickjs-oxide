use super::*;
use oxide_core::bytecode::{CodeUnit, Opcode};

fn position_at(unit: &CodeUnit, pc: u32) -> Option<(u32, u32)> {
    unit.position(pc)
}

#[test]
fn debug_metadata_tracks_operator_call_and_source_slices() {
    let source = "(function outer(){ return (function inner(){ return 1n + 1; })(); })()";
    let (runtime, root_id) =
        lower_script_unit(source.as_bytes(), "<cmdline>", DebugInfoMode::Full).unwrap();
    let root = runtime.code().get(root_id);
    let outer_id = root.children[0];
    let outer = runtime.code().get(outer_id);
    let inner_id = outer.children[0];
    let inner = runtime.code().get(inner_id);

    let root_call = root
        .code
        .iter()
        .rposition(|insn| insn.op == Opcode::Call)
        .unwrap() as u32;
    let outer_call = outer
        .code
        .iter()
        .rposition(|insn| insn.op == Opcode::Call)
        .unwrap() as u32;
    let inner_add = inner
        .code
        .iter()
        .position(|insn| matches!(insn.op, Opcode::Add | Opcode::AddI))
        .unwrap() as u32;

    // 1-based line/column positions match 0-based columns 55, 19, 68.
    assert_eq!(position_at(inner, inner_add), Some((1, 56)));
    assert_eq!(position_at(outer, outer_call), Some((1, 20)));
    assert_eq!(position_at(root, root_call), Some((1, 69)));
    assert_eq!(root.source(), None);
    assert_eq!(
        outer.source(),
        Some(b"function outer(){ return (function inner(){ return 1n + 1; })(); }".as_slice())
    );
    assert_eq!(
        inner.source(),
        Some(b"function inner(){ return 1n + 1; }".as_slice())
    );
}

#[test]
fn call_and_construct_debug_sites_follow_quickjs_tokens() {
    let (runtime, call_root_id) =
        lower_script_unit(b"Error()", "calls.js", DebugInfoMode::Full).unwrap();
    let call_root = runtime.code().get(call_root_id);
    let call_pc = call_root
        .code
        .iter()
        .position(|insn| insn.op == Opcode::Call)
        .unwrap() as u32;
    assert_eq!(position_at(call_root, call_pc), Some((1, 6)));

    let construct_source = "(function f(){ return new Error('x'); })";
    let (runtime, root_id) = lower_script_unit(
        construct_source.as_bytes(),
        "construct.js",
        DebugInfoMode::Full,
    )
    .unwrap();
    let ctor = runtime.code().get(runtime.code().get(root_id).children[0]);
    let construct_pc = ctor
        .code
        .iter()
        .position(|insn| insn.op == Opcode::New)
        .unwrap() as u32;
    let left_paren = (construct_source.find("Error(").unwrap() + "Error".len()) as u32;
    assert_eq!(position_at(ctor, construct_pc), Some((1, left_paren + 1)));

    let no_parens_source = "(function f(){ return new Error; })";
    let (runtime, root_id) = lower_script_unit(
        no_parens_source.as_bytes(),
        "construct.js",
        DebugInfoMode::Full,
    )
    .unwrap();
    let ctor = runtime.code().get(runtime.code().get(root_id).children[0]);
    let construct_pc = ctor
        .code
        .iter()
        .position(|insn| insn.op == Opcode::New)
        .unwrap() as u32;
    let semicolon = (no_parens_source.find("Error;").unwrap() + "Error".len()) as u32;
    assert_eq!(position_at(ctor, construct_pc), Some((1, semicolon + 1)));
}

#[test]
fn debug_info_mode_controls_debug_payload() {
    let (runtime, root_id) = lower_script_unit(
        b"(function(){})",
        "strip-source-unique.js",
        DebugInfoMode::StripSource,
    )
    .unwrap();
    let child = runtime.code().get(runtime.code().get(root_id).children[0]);
    assert_eq!(child.definition(), Some((1, 2)));
    assert_eq!(child.source(), None);

    let (runtime, root_id) = lower_script_unit(
        b"(function(){})",
        "strip-debug-unique.js",
        DebugInfoMode::StripDebug,
    )
    .unwrap();
    let child = runtime.code().get(runtime.code().get(root_id).children[0]);
    assert_eq!(child.definition(), None);
    assert_eq!(child.source(), None);
}
