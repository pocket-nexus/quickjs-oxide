use super::run_tests::run_on_core;
use super::tests::function;

#[test]
fn branch_closures_keep_their_cells_after_the_frame_drops_its_references() {
    let source = r#"
        function setup(a, b, save) {
            if (a) { const x = a; save(() => x); }
            if (b) { let y = b; save(() => ++y); save(() => y); }
            return a + b;
        }
        const callbacks = [];
        print(setup(0, 0, f => callbacks.push(f)), callbacks.length);
        print(setup(5, 6, f => callbacks.push(f)), callbacks.length);
        print(callbacks[0](), callbacks[1](), callbacks[2]());
    "#;
    let code = function(source, "setup");
    assert!(
        !code.iter().any(|op| op.starts_with("CloseCell")),
        "{code:#?}"
    );
    for slot in ["l0", "l1"] {
        assert!(code.contains(&format!("LoadUndefined {slot}")), "{code:#?}");
    }
    assert_eq!(run_on_core(source), "0 0\n11 3\n5 7 7\n");
}

#[test]
fn loop_back_edge_requires_detaching_even_without_a_later_textual_use() {
    let source = r#"
        function collect() {
            let readers = [];
            for (let i = 0; i < 3; i++) {
                const item = i;
                readers.push(() => item);
            }
            return readers;
        }
        print(collect().map(f => f()).join());
    "#;
    let code = function(source, "collect");
    assert!(code.contains(&"CloseCell l2".to_owned()), "{code:#?}");
    assert_eq!(run_on_core(source), "0,1,2\n");
}

#[test]
fn later_capture_or_write_alone_needs_the_detached_cell() {
    // The body returns before the first back edge. The only remaining use
    // of i in the first function is through the closure's capture list.
    let source = r#"
        function capture() {
            for (let i = 8;;) { return () => i; }
        }
        function write() {
            for (let i = 9, old = () => i;;) { i = 10; return old; }
        }
        print(capture()(), write()());
    "#;
    for name in ["capture", "write"] {
        let code = function(source, name);
        assert!(code.contains(&"CloseCell l0".to_owned()), "{code:#?}");
    }
    assert_eq!(run_on_core(source), "8 9\n");
}

#[test]
fn later_loop_and_hoisted_closure_keep_the_right_binding_and_tdz() {
    let source = r#"
        function make(early) {
            let result;
            {
                function read() { return value; }
                if (early) read();
                let value = 40;
                result = read;
            }
            for (let n = 0; n < 2; n++) result();
            return result;
        }
        print(make(false)());
        try { make(true); } catch (e) { print(e.name); }
    "#;
    let code = function(source, "make");
    assert!(
        !code.iter().any(|op| op.starts_with("CloseCell")),
        "{code:#?}"
    );
    assert_eq!(run_on_core(source), "40\nReferenceError\n");
}

#[test]
fn dropping_a_local_preserves_mapped_parameters_and_transitive_captures() {
    let source = r#"
        function relay(value, save) {
            const args = arguments;
            { let first = value; save(() => () => first + value); }
            args[0] = 40;
        }
        let make;
        relay(2, f => make = f);
        print(make()());
    "#;
    let code = function(source, "relay");
    assert!(
        !code.iter().any(|op| op.starts_with("CloseCell")),
        "{code:#?}"
    );
    assert_eq!(run_on_core(source), "42\n");
}

#[test]
fn handlers_suspension_and_direct_eval_keep_the_ordinary_close() {
    let source = r#"
        function handler(save) {
            try { { let x = 3; save(() => x); } throw 1; }
            catch (e) { print(e); } finally { print('done'); }
        }
        function* generator(save) {
            { let x = 5; save(() => x); }
            yield 2;
        }
        function dynamic(save) {
            { let x = 7; save(() => x); }
            eval('0');
        }
        const callbacks = [], save = f => callbacks.push(f);
        handler(save);
        print(generator(save).next().value);
        dynamic(save);
        print(callbacks.map(f => f()).join());
    "#;
    for name in ["handler", "generator", "dynamic"] {
        let code = function(source, name);
        assert!(
            code.iter().any(|op| op.starts_with("CloseCell")),
            "{name}: {code:#?}"
        );
    }
    assert_eq!(run_on_core(source), "1\ndone\n2\n3,5,7\n");
}

#[test]
fn spilled_cell_is_released_without_a_reload_or_a_clone() {
    let locals: String = (0..300).map(|i| format!("var a{i} = {i};")).collect();
    let source = format!(
        "function wide(save) {{ {locals} {{ let x = 42; save(() => x); }} return a299; }}
         var read; print(wide(f => read = f), read());"
    );
    let code = function(&source, "wide");
    assert!(
        !code.iter().any(|op| op.starts_with("CloseCell")),
        "{code:#?}"
    );
    assert!(
        code.windows(2)
            .any(|pair| pair[0].starts_with("LoadUndefined ") && pair[1].starts_with("StoreSlot ")),
        "{code:#?}"
    );
    assert_eq!(run_on_core(&source), "299 42\n");
}
