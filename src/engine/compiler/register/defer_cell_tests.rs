//! Allocation placement for captured lexical locals.

use oxide_core::bytecode::Opcode;
use oxide_core::{Runtime, RuntimeOptions, Value};

use super::{lower_script, run_tests::run_on_core};
use crate::engine::api::image::compile_script_image;
use crate::engine::compiler::compile_unlinked_script;

fn ops(source: &str) -> Vec<Opcode> {
    let script = compile_unlinked_script(source).unwrap();
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let root = lower_script(&mut runtime, &script).unwrap().root;
    let function = runtime.code().get(root).children[0];
    runtime
        .code()
        .get(function)
        .code
        .iter()
        .map(|insn| insn.op)
        .collect()
}

#[test]
fn optional_callbacks_box_only_after_each_branch() {
    let source = "
        function bind(obj, add) {
            if (obj.a) { const fn = obj.a; add(() => fn()); }
            if (obj.b) { const fn = obj.b; add(() => fn()); }
        }
        var callbacks = [];
        bind({b: () => 4}, x => callbacks.push(x));
        bind({a: () => 2}, x => callbacks.push(x));
        print(callbacks[0](), callbacks[1]());";
    let flow: Vec<_> = ops(source)
        .into_iter()
        .filter(|op| {
            matches!(
                op,
                Opcode::JFalse
                    | Opcode::NewCellEmpty
                    | Opcode::ClearCell
                    | Opcode::NewCell
                    | Opcode::StoreCell
                    | Opcode::MakeClosure
            )
        })
        .collect();
    use Opcode::{JFalse, MakeClosure, NewCell};
    assert_eq!(
        flow,
        [JFalse, NewCell, MakeClosure, JFalse, NewCell, MakeClosure]
    );
    assert_eq!(run_on_core(source), "4 2\n");
}

#[test]
fn image_skips_the_cell_on_early_return_and_keeps_the_bound_value_alive() {
    let image = compile_script_image(
        b"(function (ok) { if (!ok) return null; let x = { n: 40 }; return () => ++x.n; })",
        "cell.js",
    )
    .unwrap();
    let mut runtime = Runtime::new(RuntimeOptions::default()).unwrap();
    let script = runtime.load_image(&image).unwrap();
    let f = runtime.run_script(script).unwrap();
    let handle = runtime.hold(f);
    runtime.run_gc();
    let before = runtime.memory_report();
    let skipped = runtime.call(f, Value::UNDEFINED, &[Value::FALSE]).unwrap();
    assert!(skipped.is_null());
    // register-stress deliberately allocates a spill scope on every call.
    if !cfg!(feature = "register-stress") {
        let after = runtime.memory_report();
        assert_eq!(after.gc.collections, before.gc.collections);
        assert_eq!(after.allocated_since_gc, before.allocated_since_gc);
        assert_eq!(after.objects.live, before.objects.live);
    }
    let closure = runtime.call(f, Value::UNDEFINED, &[Value::TRUE]).unwrap();
    let saved = runtime.hold(closure);
    runtime.release(handle);
    runtime.run_gc();
    for n in [41, 42] {
        assert_eq!(
            runtime
                .call(closure, Value::UNDEFINED, &[])
                .unwrap()
                .as_int32(),
            Some(n)
        );
    }
    runtime.release(saved);
}

#[test]
fn closures_and_parent_share_one_cell_even_with_mapped_arguments() {
    let source = "
        function f(x) {
            if (!x) return;
            let y = x;
            let read = () => x + y;
            arguments[0] = 10;
            y += 2;
            return [read, () => ++y];
        }
        var pair = f(1);
        print(pair[0](), pair[1](), pair[0]());";
    let code = ops(source);
    assert!(code.contains(&Opcode::NewCell));
    assert!(!code.contains(&Opcode::NewCellEmpty));
    assert_eq!(run_on_core(source), "13 4 14\n");
}

#[test]
fn captures_before_initialization_keep_the_tdz_and_binding_identity() {
    let source = "
        function f(early) {
            function read() { return x; }
            if (early) return read();
            let x = 42;
            return read();
        }
        try { f(true); } catch (e) { print(e.name); }
        print(f(false));";
    assert!(ops(source).contains(&Opcode::NewCellEmpty));
    assert_eq!(run_on_core(source), "ReferenceError\n42\n");

    let read = "function f() { let x = x; return () => x; }
                try { f(); } catch(e) { print(e.name); }";
    assert!(ops(read).contains(&Opcode::NewCellEmpty));
    assert_eq!(run_on_core(read), "ReferenceError\n");

    let recursive = "function f() { const x = () => x; return x === x(); } print(f());";
    assert!(ops(recursive).contains(&Opcode::NewCellEmpty));
    assert_eq!(run_on_core(recursive), "true\n");
}

#[test]
fn switch_entry_can_skip_an_initializer_but_still_capture_the_binding() {
    let source = "
        function f(i) {
            switch (i) {
                case 1: let x = 7;
                case 2: return () => x;
            }
        }
        print(f(1)());
        try { f(2)(); } catch (e) { print(e.name); }";
    assert!(ops(source).contains(&Opcode::NewCellEmpty));
    assert_eq!(run_on_core(source), "7\nReferenceError\n");
}

#[test]
fn loops_handlers_and_eval_keep_eager_cells() {
    for (source, result) in [
        (
            "function f(n) {
            var a = [];
            while (n) { let x = n--; a.push(() => x); }
            return a[0]() + a[1]();
         } print(f(2));",
            "3\n",
        ),
        (
            "function f() {
            try { let x = 7; throw () => x; } catch (e) { return e(); }
         } print(f());",
            "7\n",
        ),
        (
            "function f() { eval(2); let x = 3; return () => x; } print(f()());",
            "3\n",
        ),
    ] {
        assert!(ops(source).contains(&Opcode::NewCellEmpty), "{source}");
        assert_eq!(run_on_core(source), result);
    }
}

#[test]
fn a_spilled_binding_keeps_its_initial_heap_value() {
    let locals = (0..260)
        .map(|i| format!("v{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let source = format!(
        "
        function f(ok) {{
            var {locals};
            if (ok) {{ const x = {{n: 42}}; return () => x.n; }}
        }}
        print(f(false), f(true)());"
    );
    let code = ops(&source);
    assert!(code.contains(&Opcode::NewSpill));
    assert!(
        code.windows(2)
            .any(|pair| pair == [Opcode::NewCell, Opcode::StoreSlot])
    );
    assert_eq!(run_on_core(&source), "undefined 42\n");
}
