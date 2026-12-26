//! The lowering's code: the symbolic-stack rules, captured bindings,
//! handlers, and the corpus. These tests check the code itself (`run_tests`
//! runs it), and every lowered unit passes the code store's validator.

use std::path::Path;

use oxide_core::Runtime;
use oxide_core::bytecode::CodeUnitId;
use oxide_core::heap::gc::HeapLimits;

use super::{LowerError, lower_script};

fn runtime() -> Runtime {
    Runtime::new(HeapLimits::default()).unwrap()
}

fn lower(source: &str) -> Result<(Runtime, CodeUnitId), LowerError> {
    let mut runtime = runtime();
    let lowered = lower_script(&mut runtime, source)?;
    let heap = runtime.heap();
    let bytecode = heap.function_bytecode(lowered.function).unwrap();
    assert_eq!(heap.bytecode_unit(bytecode), lowered.root);
    Ok((runtime, lowered.root))
}

/// The disassembly of every unit, root first.
fn disassemble(source: &str) -> Vec<String> {
    let (runtime, root) = lower(source).unwrap_or_else(|error| panic!("{error}"));
    runtime
        .code()
        .tree(root)
        .into_iter()
        .map(|unit| runtime.disassemble(unit))
        .collect()
}

/// The instruction lines of the unit named `name`, without PCs.
pub(super) fn function(source: &str, name: &str) -> Vec<String> {
    let units = disassemble(source);
    let unit = units
        .iter()
        .find(|text| text.starts_with(&format!("{name}:")))
        .unwrap_or_else(|| panic!("no unit {name} in {units:#?}"));
    unit.lines()
        .skip(1)
        .map(|line| {
            let line = line.trim_start();
            match line.split_once("  ") {
                Some((pc, rest)) if pc.chars().all(|c| c.is_ascii_digit()) => {
                    rest.split_whitespace().collect::<Vec<_>>().join(" ")
                }
                _ => line.to_owned(),
            }
        })
        .collect()
}

/// Under `register-stress`, every function enters Tier 3 and starts with
/// `NewSpill spill, <slots>`. Strip that single prologue instruction in stress
/// mode while keeping default mode strict (no `NewSpill` allowed).
fn body_after_stress_prologue(code: &[String]) -> &[String] {
    if cfg!(feature = "register-stress") {
        assert!(
            code.first()
                .is_some_and(|line| line.starts_with("NewSpill spill, ")),
            "expected NewSpill prologue under register-stress: {code:#?}"
        );
        &code[1..]
    } else {
        code
    }
}

#[test]
fn locals_are_read_in_place_and_results_retarget_into_locals() {
    let code = function(
        "function work(n) { var sum = 0; while (n > 0) { sum = sum + 1; n = n - 1; } return sum; }",
        "work",
    );
    if cfg!(feature = "register-stress") {
        assert_eq!(
            code,
            [
                "NewSpill spill, 0",
                "LoadInt l0, 0",
                "JNgtI p0, 0, @6",
                "AddI l0, l0, 1",
                "SubI p0, p0, 1",
                "JGtI p0, 0, @3",
                "Return l0",
            ]
        );
    } else {
        assert_eq!(
            code,
            [
                "LoadInt l0, 0",
                "JNgtI p0, 0, @5",
                "AddI l0, l0, 1",
                "SubI p0, p0, 1",
                "JGtI p0, 0, @2",
                "Return l0",
            ]
        );
    }
}

#[test]
fn a_counted_loop_is_a_compare_jump_and_an_increment() {
    let code = function(
        "function work(n) { var sum = 0; for (var i = 0; i < n; i++) sum = sum + i; return sum; }",
        "work",
    );
    // One dispatch per iteration besides the body: the back edge repeats
    // the fused compare-jump, negated; `i++` is one increment in place.
    if cfg!(feature = "register-stress") {
        assert_eq!(
            code,
            [
                "NewSpill spill, 0",
                "LoadInt l0, 0",
                "LoadInt l1, 0",
                "JNlt l1, p0, @7",
                "Add l0, l0, l1",
                "Inc l1, l1",
                "JLt l1, p0, @4",
                "Return l0",
            ]
        );
    } else {
        assert_eq!(
            code,
            [
                "LoadInt l0, 0",
                "LoadInt l1, 0",
                "JNlt l1, p0, @6",
                "Add l0, l0, l1",
                "Inc l1, l1",
                "JLt l1, p0, @3",
                "Return l0",
            ]
        );
    }
}

#[test]
fn dispatch_hints_are_local_to_a_single_entry_and_handler_region() {
    use oxide_core::Opcode::*;
    let (runtime, root) = lower(
        "function work(box, x, y) {
             var n = 0; let limit = box.limit;
             while (n < limit) { n++; }
             try { return ((x + y) | 0) + ((y - 1) | 4) + n; }
             catch (e) { return -1; }
         }",
    )
    .unwrap();
    let unit = runtime.code().get(runtime.code().get(root).children[0]);
    let mut pairs = Vec::new();
    for (i, pair) in unit.code.windows(2).enumerate() {
        let [first, second] = pair else {
            unreachable!()
        };
        if matches!(second.op, BitOrI | Mov | JmpBack) && second.c == 1 {
            let pc = i as u32 + 1;
            assert!(!unit.code.iter().any(|k| k.has_target() && k.imm == pc));
            assert!(
                !unit
                    .handlers()
                    .iter()
                    .any(|h| [h.start, h.end, h.target].contains(&pc))
            );
            pairs.push((first.op, second.op));
        }
    }
    for expected in [
        (Add, BitOrI),
        (SubI, BitOrI),
        (Inc, JmpBack),
        (CheckInit, Mov),
    ] {
        assert!(
            pairs.contains(&expected),
            "{pairs:?}\n{}",
            runtime.disassemble(runtime.code().get(root).children[0])
        );
    }
}

#[test]
fn double_tail_never_spans_an_alternate_entry() {
    use oxide_core::Opcode::*;
    let (runtime, root) = lower(
        "function chain(a,b,c,d,e) { return (d + c * (a + b)) * e; }
         function join(a,b,c,d,e) { return (d + c * (a ? a + b : b + a)) * e; }",
    )
    .unwrap();
    let ids = &runtime.code().get(root).children;
    let chain = &runtime.code().get(ids[0]).code;
    assert!(
        chain
            .windows(4)
            .any(|w| w[0].imm == 3 && [w[0].op, w[1].op, w[2].op, w[3].op] == [Add, Mul, Add, Mul]),
        "{}",
        runtime.disassemble(ids[0])
    );
    let join = &runtime.code().get(ids[1]).code;
    assert!(join.iter().all(|k| k.op != Add || k.imm == 0));
}

#[test]
fn prefix_element_reads_keep_both_fault_positions() {
    let code = function("function f(a,k) { return a[++k]; }", "f");
    let body = body_after_stress_prologue(&code);
    assert_eq!(body[..2], ["IncGetElem p1, p1", "GetElem t0, p0, p1"]);
    let code = function("function f(a,k) { return a[k++]; }", "f");
    assert!(!code.iter().any(|line| line.starts_with("IncGetElem")));
}

#[test]
fn rule_two_reads_the_old_value_before_a_write() {
    let code = function("function f(x) { return x + (x = 2); }", "f");
    let body = body_after_stress_prologue(&code);
    assert_eq!(
        body[..3],
        [
            "Mov t0, p0".to_owned(),
            "LoadInt p0, 2".to_owned(),
            "AddI t0, t0, 2".to_owned(),
        ]
    );

    // As an expression, the old value of `x++` is live.
    let code = function("function g(x) { x = x++ + x; return x; }", "g");
    let body = body_after_stress_prologue(&code);
    // The old x is copied before the increment writes it back.
    assert_eq!(
        body[..3],
        [
            "ToNumeric t0, p0".to_owned(),
            "Inc p0, t0".to_owned(),
            "Add p0, t0, p0".to_owned(),
        ]
    );
}

#[test]
fn lexical_reads_check_the_tdz_once_per_block() {
    let code = function("function f() { let a = 1; let b = a + a; return b; }", "f");
    let checks = code
        .iter()
        .filter(|line| line.starts_with("CheckInit"))
        .count();
    assert!(checks <= 2, "{code:#?}");
    let body = body_after_stress_prologue(&code);
    assert!(body[0].starts_with("LoadEmpty"), "{code:#?}");
}

#[test]
fn per_iteration_bindings_get_fresh_cells() {
    let source = "function make() { var fns = []; \
                  for (let i = 0; i < 3; i++) fns.push(() => i); return fns; }";
    let make = function(source, "make");
    assert!(
        make.iter().any(|line| line.starts_with("NewCellEmpty")),
        "{make:#?}"
    );
    assert!(
        make.iter()
            .filter(|line| line.starts_with("CloseCell"))
            .count()
            >= 2,
        "{make:#?}"
    );
    assert!(
        make.iter().any(|line| line.starts_with("MakeClosure")),
        "{make:#?}"
    );
    let units = disassemble(source);
    let arrow = units.last().unwrap();
    assert!(arrow.contains("LoadCaptured"), "{arrow}");
    assert!(arrow.contains("capture c0 <- parent 2"), "{arrow}");
    assert_eq!(
        arrow.matches("LoadCaptured").count(),
        1,
        "the TDZ check reads the loaded value: {arrow}"
    );
}

#[test]
fn captured_parameters_are_boxed_and_outer_captures_relay() {
    let source = "function outer(a) { var b = 1; \
                  return function() { return function() { return a + b; }; }; }";
    let outer = function(source, "outer");
    let body = body_after_stress_prologue(&outer);
    assert_eq!(body[0], "NewCell p0, p0");
    assert_eq!(body[1], "NewCell l0, l0");
    let expected_store = if cfg!(feature = "register-stress") {
        "StoreCell l0, t3"
    } else {
        "StoreCell l0, t0"
    };
    assert!(outer.contains(&expected_store.to_owned()), "{outer:#?}");
    let units = disassemble(source);
    let innermost = units.last().unwrap();
    assert!(innermost.contains("capture c0 <- parent c0"), "{innermost}");
    assert!(innermost.contains("capture c1 <- parent c1"), "{innermost}");
}

#[test]
fn calls_overlap_the_callee_window() {
    let code = function(
        "function unit() { return 1; } \
         function work(n) { var sum = 0; for (var i = 0; i < n; i++) sum = sum + unit(); return sum; }",
        "work",
    );
    // Uncaptured `sum` lives in `l0`, so the callee lands directly in `t0`.
    assert!(
        code.contains(&"GetGlobal t0, .unit, ic0".to_owned()),
        "{code:#?}"
    );
    if cfg!(feature = "register-stress") {
        // Under `register-stress`, calls stage arguments in the disjoint scratch
        // pool (`t3..`) while still retargeting the result into `t0`.
        assert!(code.contains(&"Mov t3, t0".to_owned()), "{code:#?}");
        assert!(code.contains(&"Call t0, t3, 0".to_owned()), "{code:#?}");
    } else {
        assert!(code.contains(&"Call t0, t0, 0".to_owned()), "{code:#?}");
    }
    assert!(code.contains(&"Add l0, l0, t0".to_owned()), "{code:#?}");

    // When a computed LHS temp (`o.x`) is live across the call at `t0`, the
    // callee window shifts above it to `t1` (or the scratch pool under
    // `register-stress`).
    let nested = function(
        "function unit() { return 1; } function g(o) { return o.x + unit(); }",
        "g",
    );
    assert!(
        nested.contains(&"GetField t0, p0, .x, ic0".to_owned()),
        "{nested:#?}"
    );
    assert!(
        nested.contains(&"GetGlobal t1, .unit, ic1".to_owned()),
        "{nested:#?}"
    );
    if cfg!(feature = "register-stress") {
        assert!(nested.contains(&"Mov t3, t1".to_owned()), "{nested:#?}");
        assert!(nested.contains(&"Call t1, t3, 0".to_owned()), "{nested:#?}");
    } else {
        assert!(nested.contains(&"Call t1, t1, 0".to_owned()), "{nested:#?}");
    }
    assert!(nested.contains(&"Add t0, t0, t1".to_owned()), "{nested:#?}");

    let code = function("function m(o) { return o.f(1, 2); }", "m");
    let body = body_after_stress_prologue(&code);
    if cfg!(feature = "register-stress") {
        assert_eq!(
            body[..6],
            [
                "GetField t1, p0, .f, ic0".to_owned(),
                "Mov t3, p0".to_owned(),
                "Mov t4, t1".to_owned(),
                "LoadInt t5, 1".to_owned(),
                "LoadInt t6, 2".to_owned(),
                "CallMethod t0, t3, 2".to_owned(),
            ]
        );
    } else {
        // The method is read from the receiver in place into `t1`; the receiver is
        // copied to `t0` (the base of the call window) with zero extra moves.
        assert_eq!(
            body[..5],
            [
                "GetField t1, p0, .f, ic0".to_owned(),
                "Mov t0, p0".to_owned(),
                "LoadInt t2, 1".to_owned(),
                "LoadInt t3, 2".to_owned(),
                "CallMethod t0, t0, 2".to_owned(),
            ]
        );
    }
}

#[test]
fn constructors_record_their_this_slots() {
    let units = disassemble("function P(i) { this.x = i; this.y = i; this.x = 2; } new P(1);");
    let constructor = units.iter().find(|unit| unit.starts_with("P:")).unwrap();
    assert!(constructor.contains("this slots 2"), "{constructor}");
    let root = &units[0];
    // The result of the statement retargets into the script's completion
    // local (with the constructor call window in `t0`, or scratch `t3` under
    // `register-stress`).
    let expected_new = if cfg!(feature = "register-stress") {
        "New                 l0, t3, 1, ic"
    } else {
        "New                 l0, t0, 1, ic"
    };
    assert!(root.contains(expected_new), "{root}");
}

#[test]
fn literals_reserve_their_slots_and_elements() {
    let code = function(
        "function f(a) { var o = {x: 1, y: a}; return [a, 2, o]; }",
        "f",
    );
    let body = body_after_stress_prologue(&code);
    assert_eq!(body[0], "NewObjectLit t0, 2, ic0");
    assert!(
        code.contains(&"InitField t0, p0, .y".to_owned()),
        "{code:#?}"
    );
    let expected_array = if cfg!(feature = "register-stress") {
        "NewArray t0, [t3..t5]"
    } else {
        "NewArray t0, [t0..t2]"
    };
    assert!(code.contains(&expected_array.to_owned()), "{code:#?}");
}

#[test]
fn finally_runs_on_every_exit_path() {
    let code = function(
        "function f(x) { try { if (x) return 1; g(); } catch (e) { return e; } finally { h(); } return 2; }",
        "f",
    );
    let gosubs = code.iter().filter(|line| line.starts_with("Gosub")).count();
    // The return in try, normal completion of try, return in catch, normal
    // completion of catch, and the rethrow path.
    assert!(gosubs >= 4, "{code:#?}");
    assert!(
        code.iter().any(|line| line.starts_with("Ret ")),
        "{code:#?}"
    );
    let handlers: Vec<_> = code
        .iter()
        .filter(|line| line.starts_with("handler"))
        .collect();
    assert!(handlers.len() >= 2, "{code:#?}");
}

#[test]
fn nested_handlers_are_innermost_first_at_their_depths() {
    let source = "function f(a) { var r = [a, (function () { \
                  try { try { throw 1; } catch (e) { throw e + 1; } } catch (e2) { return e2; } })()]; \
                  return r; }";
    let units = disassemble(source);
    let inner = units.last().unwrap();
    let handlers: Vec<&str> = inner
        .lines()
        .filter(|line| line.contains("handler"))
        .collect();
    // Register HIR elides pass-through catch-body handlers, leaving the inner
    // try handler followed by the enclosing outer try handler.
    assert_eq!(handlers.len(), 2, "{inner}");
    let range = |line: &str| -> (u32, u32) {
        let range = line.split_whitespace().nth(1).unwrap();
        let (start, end) = range.split_once("..").unwrap();
        (start[1..].parse().unwrap(), end[1..].parse().unwrap())
    };
    let (inner_range, outer_range) = (range(handlers[0]), range(handlers[1]));
    assert!(outer_range.0 <= inner_range.0 && inner_range.1 <= outer_range.1);
}

#[test]
fn alternating_catch_and_iterator_regions_split_into_runs() {
    let code = function(
        "function f(a) { for (const x of a) { try { for (const y of x) { \
         try { g(y); } catch (e) { h(e); } k(); } } catch (e) { m(e); } n(); } return 0; }",
        "f",
    );
    let handlers: Vec<(u32, u32, u32)> = code
        .iter()
        .filter(|line| line.starts_with("handler"))
        .map(|line| {
            let mut parts = line.split_whitespace();
            let _ = parts.next(); // "handler"
            let range = parts.next().unwrap();
            let _ = parts.next(); // "->"
            let target = parts.next().unwrap().trim_end_matches(',');
            let (start, end) = range.split_once("..").unwrap();
            (
                start[1..].parse().unwrap(),
                end[1..].parse().unwrap(),
                target[1..].parse().unwrap(),
            )
        })
        .collect();
    // Innermost try, inner for-of (2 runs), outer try (3 runs), outer for-of (3 runs).
    assert!(handlers.len() >= 6, "{code:#?}");
    // Innermost try range is strictly inside at least 3 enclosing handlers
    // (inner for-of, outer try, outer for-of) that appear after it.
    let (inner_s, inner_e, _) = handlers[0];
    assert!(
        handlers[1..]
            .iter()
            .filter(|&&(s, e, _)| s <= inner_s && inner_e <= e)
            .count()
            >= 3,
        "innermost try @{inner_s}..@{inner_e} not enclosed by 3 outer handlers: {handlers:?}"
    );
    // The inner iterator's throw-close stub is itself covered by the outer try and outer iterator.
    let inner_iter_target = handlers[1].2;
    assert!(
        handlers
            .iter()
            .filter(|&&(s, e, _)| s <= inner_iter_target && inner_iter_target < e)
            .count()
            >= 2,
        "inner iterator stub @{inner_iter_target} not enclosed by outer handlers: {handlers:?}"
    );
}

#[test]
fn handler_resumes_above_live_operands() {
    // The array literal's first element is live below the try expression.
    let code = function(
        "function f(a) { return [a, (() => { try { return g(); } catch (e) { return 0; } })()]; }",
        "f",
    );
    assert!(
        code.iter().any(|line| line.starts_with("MakeClosure")),
        "{code:#?}"
    );
}

/// Generators, classes, for-of, spread, destructuring, methods, async
/// functions and private names all lower.
#[test]
fn generators_classes_and_iteration_lower() {
    for source in [
        "function* g() { yield 1; }",
        "class C {}",
        "for (const x of [1]) {}",
        "var o = { ...{ a: 1 } };",
        "function f({ a }) { return a; }",
        "var f = function () { return { m() {} }; };",
        "async function f() { await 1; }",
        "class D extends Object { #p = 1; m() { return super.m; } }",
    ] {
        if let Err(error) = lower(source) {
            panic!("{source}: {error}");
        }
    }
}

/// Lowers every JavaScript file of the repository's oracle cases and probes.
/// Each either lowers to units that pass the validator or is rejected as a
/// front-end syntax/unsupported error.
#[test]
fn corpus_lowers_or_is_reported_unsupported() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for directory in [
        "apps/cli/tests/oracle/cases",
        "apps/cli/tests/fixtures/inputs",
        "docs/performance/probes",
    ] {
        collect_js(&root.join(directory), &mut files);
    }
    files.sort();
    assert!(files.len() > 150, "found {} files", files.len());
    let (mut lowered, mut unsupported) = (0, 0);
    let mut reasons = std::collections::BTreeMap::new();
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap();
        let source_text = crate::source::text::SourceText::from_utf8(&source);
        let Ok(tree) = crate::engine::compiler::compile_script_hir(
            &source_text,
            crate::engine::compiler::DEFAULT_EVAL_FILENAME,
        ) else {
            continue;
        };
        let mut runtime = runtime();
        match super::lower_hir_tree_into(
            &mut runtime.compiler(),
            tree,
            crate::engine::compiler::DebugInfoMode::Full,
        ) {
            Ok(_) => {
                lowered += 1;
            }
            Err(LowerError::Unsupported(construct) | LowerError::Syntax(construct)) => {
                unsupported += 1;
                *reasons.entry(construct).or_insert(0) += 1;
            }
            Err(error) => panic!("{}: {error}", path.display()),
        }
    }
    eprintln!("corpus: {lowered} lowered, {unsupported} unsupported: {reasons:?}");
    assert!(lowered > 50, "lowered {lowered}, unsupported {unsupported}");
}

/// These fixed probes lower.
#[test]
fn fixed_probes_lower() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/performance/probes/fixed");
    for name in [
        "empty_loop",
        "numeric_local_loop",
        "local_read",
        "local_read_with_setup",
        "local_move",
        "argument_move",
        "call0",
        "prop_read",
        "prop_write",
        "array_read",
        "array_write",
        "tdz",
        "type_error",
    ] {
        let path = directory.join(format!("{name}.js"));
        let source = std::fs::read_to_string(&path).unwrap();
        if let Err(error) = lower(&source) {
            panic!("{name}: {error}");
        }
    }
}

fn collect_js(directory: &Path, files: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_js(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "js") {
            files.push(path);
        }
    }
}

#[test]
fn print_probe_disassembly() {
    let Ok(names) = std::env::var("DUMP_PROBES") else {
        return;
    };
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/performance/probes/fixed");
    for name in names.split(',') {
        let source = std::fs::read_to_string(directory.join(format!("{name}.js"))).unwrap();
        println!("==== {name}\n{source}");
        for unit in disassemble(&source) {
            println!("{unit}");
        }
    }
}

#[test]
fn call_plans_and_slot_reuse_stay_compact() {
    use oxide_core::bytecode::{NO_SPILL, Opcode};

    // 1. Short methods with implicit ReturnUndefined stay compact so CallPlan
    //    recognizes Store / Transfer / BitTestOrCompare fast paths.
    let (rt, _root) = lower(
        "var S1 = 1, S2 = 4;
         function setV(v) { this.v = v; }
         function transfer() { this.a = this.b; }
         function isHeld() { return (this.state & S1) != 0 || this.state == S2; }",
    )
    .expect("compile methods");
    let find_unit = |name: &str| {
        let prefix = format!("{name}:");
        rt.code()
            .units()
            .find(|(id, _)| rt.disassemble(*id).starts_with(&prefix))
            .map(|(_, u)| u)
            .unwrap_or_else(|| panic!("missing child {name}"))
    };
    fn body_code(unit: &oxide_core::bytecode::CodeUnit) -> &[oxide_core::bytecode::Insn] {
        if cfg!(feature = "register-stress") {
            assert_eq!(
                unit.code.first().map(|i| i.op),
                Some(Opcode::NewSpill),
                "expected NewSpill prologue under register-stress"
            );
            &unit.code[1..]
        } else {
            &unit.code
        }
    }

    let set_v = body_code(find_unit("setV"));
    assert_eq!(set_v.len(), 2, "setV should be SetField + ReturnUndefined");
    assert_eq!(set_v[0].op, Opcode::SetField);
    assert_eq!(set_v[1].op, Opcode::ReturnUndefined);

    let transfer = body_code(find_unit("transfer"));
    assert_eq!(
        transfer.len(),
        3,
        "transfer should be GetField + SetField + ReturnUndefined"
    );
    assert_eq!(transfer[2].op, Opcode::ReturnUndefined);

    let is_held = body_code(find_unit("isHeld"));
    assert_eq!(
        is_held.len(),
        10,
        "isHeld should emit compact 10-insn JTrue pattern without redundant JFalse+Jmp: {:?}",
        is_held.iter().map(|i| i.op).collect::<Vec<_>>()
    );
    assert_eq!(is_held[5].op, Opcode::JTrue);

    // 2. call0 probe keeps exact register count without an unused clearing slot
    //    (under `register-stress`, Tier 3 adds 1 spill + 2 temp + 8 scratch
    //    slots on top of the 4 prefix registers = 15).
    let call0_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/performance/probes/fixed/call0.js");
    let call0_src = std::fs::read_to_string(&call0_path).unwrap();
    let (call0_rt, _call0_root) = lower(&call0_src).expect("compile call0");
    let work = call0_rt
        .code()
        .units()
        .find(|(id, _)| call0_rt.disassemble(*id).starts_with("work:"))
        .map(|(_, u)| u)
        .expect("missing work");
    let max_work_regs = if cfg!(feature = "register-stress") {
        15
    } else {
        5
    };
    assert!(
        work.register_count <= max_work_regs,
        "call0 work() should not waste temp registers: got {} (limit {max_work_regs})",
        work.register_count
    );

    // 3. Sequential try/catch and for-of reuse return/iterator slots rather than
    //    growing the frame linearly.
    let mut seq = String::from("let sum = 0, x = 0;\n");
    for i in 0..400 {
        seq.push_str(&format!("try {{ sum += {i}; }} catch {{ sum -= 1; }}\n"));
        seq.push_str("for (x of [1, 2]) { sum += x; }\n");
    }
    let (seq_rt, seq_root) = lower(&seq).expect("compile sequential try/catch + for-of");
    let (_, seq_unit) = seq_rt
        .code()
        .units()
        .find(|(id, _)| *id == seq_root)
        .expect("missing seq root");
    if cfg!(feature = "register-stress") {
        assert!(
            seq_unit.register_count < 64
                && seq_unit.spill_register != NO_SPILL
                && seq_unit.spill_slots < 64,
            "sequential try/catch + for-of should pool slots under register-stress: \
             registers={} spill_register={} spill_slots={}",
            seq_unit.register_count,
            seq_unit.spill_register,
            seq_unit.spill_slots
        );
    } else {
        assert!(
            seq_unit.register_count < 64 && seq_unit.spill_register == NO_SPILL,
            "sequential try/catch + for-of should pool slots: registers={} spill_register={}",
            seq_unit.register_count,
            seq_unit.spill_register
        );
    }
}

#[test]
fn reused_lowering_plan_rpo_and_named_children_match_fresh_builds() {
    use super::opt::{LoweringPlan, PlanScratch, fill_named_children, inferred_child_names};
    use super::{LowerScratch, compute_reachable_rpo};
    use crate::engine::compiler::compile_script_hir;
    use crate::engine::compiler::hir::HirConstant;
    use crate::source::text::SourceText;

    // Diverse functions exercising object literals (<=16 and >16 fields),
    // ConcatN chains (2-op and 4-op), IncGetElem, ToNumeric+Inc, fused
    // compare branches, nullish branches, direct-store retargeting, try/catch, and
    // inferred/conflicting child names.
    let source = r#"
        function bigObj(a, b) {
            let o1 = { a: 1, b: a, c: b, d: 4 };
            let o2 = {
                k0: 0, k1: 1, k2: 2, k3: 3, k4: 4, k5: 5, k6: 6, k7: 7,
                k8: 8, k9: 9, k10: 10, k11: 11, k12: 12, k13: 13, k14: 14, k15: 15, k16: 16
            };
            let s2 = "hi" + a;
            let s4 = "a" + a + "b" + b + 1;
            let k = 0;
            let arr = [10, 20, 30];
            let v = arr[++k];
            k++;
            let fn1 = function() { return a; };
            let obj = { m() { return b; } };
            let dup = a ? function() { return 1; } : function() { return 2; };
            try {
                if (a > b) return o1.b + o2.k16 + s2.length + s4.length + v + fn1() + obj.m() + dup();
            } catch (e) {
                return e ? 1 : 0;
            }
            return k;
        }
        function small1(x) { return x + 1; }
        function small2(x, y) { let z = x * 2; if (z == null) return y; return z; }
        function empty() {}
    "#;
    let text = SourceText::from_utf8(source);
    let tree = compile_script_hir(&text, "<test>").unwrap();

    let mut scratch = LowerScratch::default();
    let mut reused_plan = LoweringPlan::default();
    let mut plan_scratch = PlanScratch::default();
    let mut name_scratch = Vec::new();
    let mut named_out = Vec::new();

    // Run twice in forward & reverse order to verify zero stale state across
    // large -> small -> empty -> large transitions.
    let order: Vec<usize> = (0..tree.functions.len())
        .chain((0..tree.functions.len()).rev())
        .collect();
    for fid in order {
        let func = tree.func(fid);
        let fresh_rpo = func.reachable_rpo();
        let reused_rpo = compute_reachable_rpo(func, &mut scratch);
        assert_eq!(reused_rpo, fresh_rpo, "RPO mismatch on function {fid}");

        let child_is_anon: Vec<bool> = func
            .constants
            .iter()
            .map(|c| {
                if let HirConstant::Child(cid) = *c {
                    tree.func(cid)
                        .function_name
                        .is_none_or(|id| tree.names.name(id).is_empty())
                } else {
                    false
                }
            })
            .collect();
        let expected_named: Vec<bool> = inferred_child_names(func, &child_is_anon)
            .into_iter()
            .map(|n| n.is_some())
            .collect();
        fill_named_children(func, &child_is_anon, &mut name_scratch, &mut named_out);
        assert_eq!(
            named_out, expected_named,
            "fill_named_children mismatch on function {fid}"
        );

        let cap_args = vec![false; func.parameters.len()];
        let cap_locals = vec![false; func.locals.len()];
        let fresh_plan = LoweringPlan::build(
            func,
            &fresh_rpo,
            &cap_args,
            &cap_locals,
            &expected_named,
            false,
            true,
        );
        reused_plan.rebuild(
            func,
            &reused_rpo,
            &cap_args,
            &cap_locals,
            &named_out,
            false,
            true,
            &mut plan_scratch,
        );
        plan_scratch.recycle_after_build();
        assert_eq!(
            reused_plan, fresh_plan,
            "reused LoweringPlan diverged from fresh build on function {fid}"
        );

        reused_plan = reused_plan.recycle();
        scratch.rpo = reused_rpo;
    }
    scratch.plan = reused_plan;
    scratch.plan_scratch = plan_scratch;
    scratch.assert_capacities_bounded();
}

#[test]
fn large_function_followed_by_small_functions_caps_scratch_and_runs_correctly() {
    use super::{TreeCache, lower_streaming_node};
    use crate::engine::compiler::hir::DebugInfoMode;
    use crate::engine::compiler::parser::context::Parser;
    use crate::engine::compiler::resolution::resolve_outline_tree;
    use crate::engine::value::JsString;
    use crate::source::coordinates::QuickJsSourceLocator;
    use crate::source::text::SourceText;
    use oxide_core::FxHashMap;
    use std::rc::Rc;

    // Build a huge function (> 5,000 VRegs/ops/blocks and > 400 branches/stores)
    // followed by small functions and verify every scratch buffer stays bounded
    // while execution results and error positions remain exact.
    let mut source = String::from("function huge(seed) {\n  let acc = seed;\n");
    for i in 0..1600 {
        source.push_str(&format!(
            "  let v{i} = (acc + {i}) ^ ({m});\n  if ((v{i} & 3) === 0) {{ acc = acc + v{i}; }} else {{ acc = acc - (v{i} & 7); }}\n",
            m = i % 31
        ));
    }
    source.push_str("  return acc;\n}\n");
    for i in 0..64 {
        source.push_str(&format!(
            "function small{i}(a, b) {{ let r = a + b + {i}; return r > 10 ? r : -r; }}\n"
        ));
    }
    source.push_str("function boom() {\n  throw new Error('pos-check');\n}\n");
    source.push_str("print(typeof huge(1), small0(5, 6), small63(1, 2));\n");
    source.push_str("try { boom(); } catch (e) { print(e.message, /:\\d+/.test(e.stack)); }\n");

    // 1. Inspect `TreeCache::scratch` capacities directly after streaming lowering.
    let text = SourceText::from_utf8(&source);
    let mut tree =
        Parser::parse_script_outline(&text, JsString::try_from_utf8("large_small.js").unwrap())
            .unwrap();
    resolve_outline_tree(&mut tree).unwrap();
    let mut rt = runtime();
    let source_index = QuickJsSourceLocator::from_bytes(text.raw_bytes())
        .index()
        .unwrap();
    let mut cache = TreeCache {
        debug_info: DebugInfoMode::Full,
        filename: Some(Rc::<str>::from("large_small.js")),
        ..TreeCache::default()
    };
    let mut constants = FxHashMap::default();
    let mut compiler = rt.compiler();
    let root = lower_streaming_node(
        &mut compiler,
        &mut tree,
        0,
        false,
        None,
        None,
        &text,
        Some(&source_index),
        &mut cache,
        &mut constants,
        None,
    )
    .expect("streaming lower huge+small");
    cache.scratch.assert_capacities_bounded();

    // Verify all child units + root were published and validated.
    assert_eq!(compiler.units().tree(root).len(), 67);

    // 2. Execute end-to-end on the core VM and verify outputs + error stack position.
    let out = super::run_tests::run_on_core(&source);
    assert_eq!(out, "number 11 66\npos-check true\n");
}
