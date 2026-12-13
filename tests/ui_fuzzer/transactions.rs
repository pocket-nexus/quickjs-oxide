//! Differential tests for transaction lowering. Replay a generated program with
//! `PUI_FUZZ_SEED=1 cargo test --features ui --test ui_fuzzer generated_transactions`.
//! Add `PUI_FUZZ_CASES=100` to explore 100 consecutive seeds starting there.
//! Replay fractional starts, message batches and workspace rollback with
//! `PUI_FUZZ_SEED=2 cargo test --features ui --test ui_fuzzer generated_boundaries`.

use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{DiffHost, DiffPair, Rng};
use quickjs_oxide::engine::api::ui::{HostEncoding, UiCheckOptions, check_ui_entry};

const A: u32 = 0x0100;
const B: u32 = 0x0200;

fn app(fields: &str, init: &str, a: &str, b: &str, view: &str) -> String {
    format!(
        r#"
import {{ defineApp, tx, share, View, Text, For, type Draft, type Focus, type Shared, type Sub }} from "perceus-ui";
interface Row {{ id: number; name: string; }}
interface Model {{ {fields} n: number; }}
function init(): Model {{ return {{ {init}, n: 0 }}; }}
const first = tx((m: Draft<Model>) => {{
    {a}
}});
const second = tx((m: Draft<Model>) => {{
    {b}
}});
function subscriptions(m: Focus<Model>, sub: Sub) {{
    sub.button("A", () => first(m));
    sub.button("B", () => second(m));
}}
function App(m: Focus<Model>) {{ return {view}; }}
export default defineApp({{init, view: App, subscriptions}});
"#
    )
}

const LENGTH: &str = "<Text>{m.items.length}</Text>";
const VALUES: &str = "<View><Text>{m.items.length}</Text><Text>{m.n}</Text></View>";
const ROWS: &str =
    r#"<View><For each={m.items} key={(r) => r.id}>{(r) => <Text>{r.name}</Text>}</For></View>"#;

fn numbers(init: &str, a: &str, b: &str, view: &str) -> String {
    app("items: number[];", &format!("items: [{init}]"), a, b, view)
}

fn keyed(init: &str, a: &str, b: &str) -> String {
    app("items: Row[];", &format!("items: [{init}]"), a, b, ROWS)
}

fn round_trip(host: &mut DiffHost, backend: &str) {
    let saved = host.encode_model();
    host.drv
        .reload_model(&mut host.rt, &saved)
        .unwrap_or_else(|err| panic!("{backend} cannot reload {saved}: {err:?}"));
    assert_eq!(host.encode_model(), saved, "{backend} changed on reload");
}

fn exercise(src: &str, encoding: HostEncoding, buttons: &[u32]) {
    eprintln!("encoding={encoding:?} buttons={buttons:?}\n{src}");
    let mut pair = DiffPair::build_and_mount(src, true, encoding);
    for (i, &button) in buttons.iter().enumerate() {
        let label = format!("press {i} mask={button:#x}");
        let (opt, reference) = pair.tick(button, &label);
        assert!(
            opt.did_step && reference.did_step,
            "{label}: subscription did not run"
        );
        // Only the out-of-bounds operations intentionally exercise recovery.
        // A matching exception in both backends must not mask a broken fixture.
        for (backend, outcome) in [("optimized", opt), ("reference", reference)] {
            if let Some(error) = outcome.step_error {
                assert!(
                    error.starts_with("RangeError:"),
                    "{label}: unexpected {backend} error: {error}"
                );
            }
        }
        let (opt, reference) = pair.tick(0, &format!("release {i}"));
        assert!(
            opt.step_error.is_none() && reference.step_error.is_none(),
            "unexpected error on release {i}: opt={opt:?} ref={reference:?}"
        );
    }
    // Check the codecs even when the two backends encoded identical text.
    round_trip(&mut pair.opt, "optimized");
    round_trip(&mut pair.ref_, "reference");
}

// Keep each minimized failure independent of RNG changes and other failing cases.
macro_rules! number_case {
    ($name:ident, $body:literal, $view:expr) => {
        #[test]
        fn $name() {
            let src = numbers("1,2,3", $body, "m.n++;", $view);
            exercise(&src, HostEncoding::Direct, &[A]);
        }
    };
}

number_case!(push_hidden, "const n = m.items.push(9); m.n = n;", LENGTH);
number_case!(push_visible, "const n = m.items.push(9); m.n = n;", VALUES);
number_case!(
    unshift_result,
    "const n = m.items.unshift(9); m.n = n;",
    VALUES
);
number_case!(
    splice_result,
    "const r = m.items.splice(0, 1); m.n = r.length;",
    VALUES
);
number_case!(splice_negative_start, "m.items.splice(-1);", VALUES);
number_case!(splice_negative_range, "m.items.splice(-1, 1);", VALUES);
number_case!(splice_fractional_count, "m.items.splice(0, 1.5);", VALUES);
number_case!(
    splice_explicit_undefined,
    "m.items.splice(1, undefined, 9);",
    VALUES
);
number_case!(insert_negative, "m.items.insert(-1, 9);", VALUES);
number_case!(swap_negative, "m.items.swap(-1, 0);", VALUES);
number_case!(remove_rollback, "m.n++; m.items.removeAt(8);", VALUES);
number_case!(move_rollback, "m.n++; m.items.move(-1, 1);", VALUES);
number_case!(non_finite_number, "m.n = m.n / 0;", LENGTH);
// DraftArray.reverse is part of the strict dialect (programming model §4.3).
number_case!(reverse_in_strict_tx, "m.items.reverse();", VALUES);

#[test]
fn recover_after_successful_tx() {
    // Seed 39. Starting with the failing operation hides a stale checkpoint.
    let src = numbers(
        "1,2,3",
        "m.n++;",
        "m.items.swap(-7, m.items.length);",
        LENGTH,
    );
    for (config, expected) in [("", 0), (", devAtomic: false", 0), (", devAtomic: true", 1)] {
        let program = src.replace(
            "view: App, subscriptions",
            &format!("view: App, subscriptions{config}"),
        );
        let mut pair = DiffPair::build_and_mount(&program, true, HostEncoding::Direct);
        assert_eq!(pair.opt.drv.dev_atomic_mode(), expected == 1);
        let (first, _) = pair.tick(A, "commit");
        assert!(first.did_step && first.step_error.is_none());
        pair.tick(0, "release");
        let (second, _) = pair.tick(B, "recover");
        assert!(second.recovered_from_error);
        assert!(
            second
                .step_error
                .as_deref()
                .is_some_and(|e| e.starts_with("RangeError:"))
        );
        pair.tick(0, "release after recovery");
        assert_eq!(
            pair.opt.encode_model(),
            format!(r#"{{"items":[1,2,3],"n":{expected}}}"#)
        );
        round_trip(&mut pair.opt, "optimized");
        round_trip(&mut pair.ref_, "reference");
    }
}

const TWO_ROWS: &str = r#"{id:1, name:"one"}, {id:2, name:"two"}"#;

#[test]
fn reappend_same_key() {
    let src = keyed(
        TWO_ROWS,
        r#"m.items.pop(); m.items.push({id:2, name:"changed"});"#,
        "m.n++;",
    );
    exercise(&src, HostEncoding::Direct, &[A]);
}

#[test]
fn clear_then_reuse_key() {
    let src = keyed(
        TWO_ROWS,
        r#"m.items.clear(); m.items.push({id:1, name:"updated"});"#,
        "m.n++;",
    );
    exercise(&src, HostEncoding::Direct, &[A]);
}

#[test]
fn shared_array_index_write() {
    let src = app(
        "doc: Shared<number[]>;",
        "doc: share([1,2,3])",
        "m.doc[0] = 10;",
        "m.n++;",
        "<Text>{m.doc[0]}</Text>",
    );
    exercise(&src, HostEncoding::Direct, &[A]);
}

#[test]
fn move_fractional_index() {
    let src = numbers(
        "1,2,3",
        "m.items.move(0, 1.5);",
        "m.n++;",
        "<Text>{m.n}</Text>",
    );
    exercise(&src, HostEncoding::Direct, &[A, B]);
    exercise(&src, HostEncoding::CommandBuffer, &[A, B]);
}

#[test]
fn boolean_template_literal_interpolation() {
    let src = app(
        "ready: boolean; opt: string | null;",
        "ready: false, opt: null",
        "m.ready = !m.ready; m.opt = m.ready ? 'yes' : null;",
        "m.n++;",
        "<Text>{`ready=${m.ready},opt=${m.opt},lit=${false}`}</Text>",
    );
    let mut pair = DiffPair::build_and_mount(&src, true, HostEncoding::Direct);
    assert_eq!(pair.opt.visible_text(), "ready=false,opt=null,lit=false");
    pair.tick(A, "toggle true");
    assert_eq!(pair.opt.visible_text(), "ready=true,opt=yes,lit=false");
    pair.tick(0, "release");
    pair.tick(A, "toggle false");
    assert_eq!(pair.opt.visible_text(), "ready=false,opt=null,lit=false");
}

#[test]
fn init_infinity_preserved() {
    let src = app(
        "hi: number; lo: number;",
        "hi: Infinity, lo: -Infinity",
        "m.n++;",
        "m.hi = 42;",
        "<Text>{`${m.hi}:${m.lo}:${m.n}`}</Text>",
    );
    let mut pair = DiffPair::build_and_mount(&src, true, HostEncoding::Direct);
    assert_eq!(pair.opt.visible_text(), "Infinity:-Infinity:0");
    pair.tick(A, "inc n");
    assert_eq!(pair.opt.visible_text(), "Infinity:-Infinity:1");
    pair.tick(0, "release");
    pair.tick(B, "set finite");
    assert_eq!(pair.opt.visible_text(), "42:-Infinity:1");
}

#[test]
fn render_throw_shows_error_screen_and_recovers() {
    let src = r#"
import { defineApp, tx, Text, type Draft, type Focus, type Sub } from "perceus-ui";
interface Model { boom: boolean; n: number; }
function init(): Model { return { boom: false, n: 0 }; }
const trigger = tx((m: Draft<Model>) => { m.boom = true; m.n++; });
const heal = tx((m: Draft<Model>) => { m.boom = false; m.n++; });
function subscriptions(m: Focus<Model>, sub: Sub) {
    sub.button("A", () => trigger(m));
    sub.button("B", () => heal(m));
}
function App(m: Focus<Model>) {
    if (m.boom) {
        throw new Error("render boom");
    }
    return <Text>{`ok:${m.n}`}</Text>;
}
export default defineApp({ init, view: App, subscriptions });
"#;
    for encoding in [HostEncoding::Direct, HostEncoding::CommandBuffer] {
        let mut pair = DiffPair::build_and_mount(src, true, encoding);
        assert_eq!(pair.opt.visible_text(), "ok:0");
        pair.tick(A, "trigger render throw");
        assert_eq!(pair.opt.visible_text(), "Error: render boom");
        assert_eq!(pair.ref_.visible_text(), "Error: render boom");
        pair.tick(0, "release");
        pair.tick(B, "recover from render error");
        assert_eq!(pair.opt.visible_text(), "ok:2");
        assert_eq!(pair.ref_.visible_text(), "ok:2");
    }
}

#[test]
fn sort_by_strict_numeric_and_stable() {
    let src = r#"
import { defineApp, tx, View, Text, For, type Draft, type Focus, type Sub } from "perceus-ui";
interface Row { id: number; score: number; name: string; }
interface Model { items: Row[]; n: number; }
function init(): Model {
    return {
        items: [
            { id: 1, score: 30, name: "c" },
            { id: 2, score: 10, name: "a1" },
            { id: 3, score: 20, name: "b" },
            { id: 4, score: 10, name: "a2" },
        ],
        n: 0,
    };
}
const sortNum = tx((m: Draft<Model>) => {
    m.items.sortBy((it) => it.score);
    m.n++;
});
const sortName = tx((m: Draft<Model>) => {
    m.items.sortBy((it) => it.name);
    m.n++;
});
function subscriptions(m: Focus<Model>, sub: Sub) {
    sub.button("A", () => sortNum(m));
    sub.button("B", () => sortName(m));
}
function App(m: Focus<Model>) {
    return (
        <View>
            <For each={m.items} key={(r) => r.id}>
                {(r) => <Text>{`${r.id}:${r.name}`}</Text>}
            </For>
        </View>
    );
}
export default defineApp({ init, view: App, subscriptions });
"#;
    for encoding in [HostEncoding::Direct, HostEncoding::CommandBuffer] {
        let mut pair = DiffPair::build_and_mount(src, true, encoding);
        pair.tick(A, "sortBy score");
        assert_eq!(pair.opt.visible_text(), "2:a1\n4:a2\n3:b\n1:c");
        pair.tick(0, "release");
        pair.tick(B, "sortBy name");
        assert_eq!(pair.opt.visible_text(), "2:a1\n4:a2\n3:b\n1:c");
    }
}

#[test]
fn shared_map_and_shared_object_draft_write_strict() {
    let src = r#"
import { defineApp, tx, share, Text, type Draft, type Focus, type Shared, type Sub } from "perceus-ui";
interface Doc { title: string; rev: number; }
interface Model {
    lookup: Shared<Map<string, number>>;
    doc: Shared<Doc>;
    n: number;
}
function init(): Model {
    return {
        lookup: share(new Map([["a", 1]])),
        doc: share({ title: "v1", rev: 1 }),
        n: 0,
    };
}
const mutate = tx((m: Draft<Model>) => {
    m.doc.title = "v2";
    m.doc.rev = 2;
    m.lookup = share(new Map([["a", 9]]));
    m.n++;
});
function subscriptions(m: Focus<Model>, sub: Sub) {
    sub.button("A", () => mutate(m));
}
function App(m: Focus<Model>) {
    return <Text>{`${m.doc.title}:${m.doc.rev}:${m.lookup.get("a") ?? 0}:${m.n}`}</Text>;
}
export default defineApp({ init, view: App, subscriptions });
"#;
    for encoding in [HostEncoding::Direct, HostEncoding::CommandBuffer] {
        let mut pair = DiffPair::build_and_mount(src, true, encoding);
        assert_eq!(pair.opt.visible_text(), "v1:1:1:0");
        pair.tick(A, "mutate shared fields");
        assert_eq!(pair.opt.visible_text(), "v2:2:9:1");
    }
}

// Mix constants with indices relative to the length *after* earlier mutations.
fn index(rng: &mut Rng) -> &'static str {
    const INDICES: &[&str] = &[
        "-7",
        "-1",
        "0",
        "1",
        "m.items.length - 1",
        "m.items.length",
        "m.items.length + 1",
    ];
    INDICES[rng.range(INDICES.len())]
}

fn numeric_tx(rng: &mut Rng) -> String {
    // Make partial commits observable even if a later operation throws.
    let mut body = String::from("m.n++;");
    for i in 0..2 + rng.range(4) {
        let at = index(rng);
        let value = rng.range(20);
        let statement = match rng.range(15) {
            0 => format!("m.items.insert({at}, {value});"),
            1 => format!("m.items.removeAt({at});"),
            2 => format!("m.items.move({at}, {});", index(rng)),
            3 => format!("m.items.swap({at}, {});", index(rng)),
            4 => format!("m.items.truncate({at});"),
            5 => "m.items.clear();".to_owned(),
            6 => format!("if (m.items.length > 0) {{ m.items[0] = {value}; }}"),
            7 | 8 => {
                let method = if rng.flip() { "pop" } else { "shift" };
                if rng.flip() {
                    format!("const v{i} = m.items.{method}(); m.n = v{i} ?? -1;")
                } else {
                    format!("m.items.{method}();")
                }
            }
            9 | 10 => {
                let method = if rng.flip() { "push" } else { "unshift" };
                let call = format!("m.items.{method}({value})");
                if rng.flip() {
                    format!("const v{i} = {call}; m.n = v{i};")
                } else {
                    format!("{call};")
                }
            }
            _ => {
                let counts = ["undefined", "-1", "0", "1", "1.5", "8", "m.items.length"];
                let count = counts[rng.range(counts.len())];
                let args = match rng.range(4) {
                    0 => at.to_owned(),
                    1 => format!("{at}, {count}"),
                    2 => format!("{at}, {count}, {value}"),
                    _ => format!("{at}, {count}, {value}, 99"),
                };
                if rng.flip() {
                    format!("const v{i} = m.items.splice({args}); m.n = v{i}.length;")
                } else {
                    format!("m.items.splice({args});")
                }
            }
        };
        body.push_str("\n    ");
        body.push_str(&statement);
    }
    body
}

// Reserve some programs for longer, in-bounds traces. Otherwise a failing
// boundary case in the first frame can obscure bugs that require prior edits.
fn guarded_tx(rng: &mut Rng) -> String {
    const OPS: &[&str] = &[
        "m.items.push(m.n);",
        "m.items.unshift(m.n);",
        "m.items.insert(m.items.length, m.n);",
        "if (m.items.length > 0) { m.items[0] = m.n; }",
        "if (m.items.length > 0) { m.items.removeAt(0); }",
        "if (m.items.length > 1) { m.items.move(0, m.items.length - 1); }",
        "if (m.items.length > 1) { m.items.swap(m.items.length - 1, 0); }",
        "m.items.splice(0, 1, m.n);",
        "m.items.truncate(3);",
    ];
    let mut body = String::from("m.n++;");
    for _ in 0..2 + rng.range(4) {
        body.push_str("\n    ");
        body.push_str(OPS[rng.range(OPS.len())]);
    }
    body
}

// Each transaction preserves the key set, even when repeated. Replacing any
// prefix/suffix in one frame must patch the content of the retained rows.
fn keyed_tx(rng: &mut Rng, len: usize, tag: char) -> String {
    let count = 1 + rng.range(len);
    let front = rng.flip();
    let offset = if front { 0 } else { len - count };
    let mut body = if count == len && rng.flip() {
        "m.items.clear();".to_owned()
    } else if front {
        "m.items.shift();".repeat(count)
    } else if rng.flip() {
        format!("m.items.truncate({offset});")
    } else {
        "m.items.pop();".repeat(count)
    };
    let insert = if front { "unshift" } else { "push" };
    for i in 0..count {
        let id = if front { count - 1 - i } else { offset + i };
        let name = rng.range(100);
        body.push_str(&format!(
            r#"
    m.items.{insert}({{id:{id}, name:"{tag}{name}"}});"#
        ));
    }
    body
}

fn generate(seed: u64) {
    let mut rng = Rng::new(seed);
    let src = if seed.is_multiple_of(4) {
        let len = 1 + rng.range(5);
        let init = (0..len)
            .map(|id| format!(r#"{{id:{id}, name:"old{id}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        keyed(
            &init,
            &keyed_tx(&mut rng, len, 'a'),
            &keyed_tx(&mut rng, len, 'b'),
        )
    } else {
        let init = (0..rng.range(7))
            .map(|_| rng.range(20).to_string())
            .collect::<Vec<_>>()
            .join(",");
        let view = if rng.flip() { VALUES } else { LENGTH };
        let tx = if seed % 4 == 2 {
            guarded_tx
        } else {
            numeric_tx
        };
        numbers(&init, &tx(&mut rng), &tx(&mut rng), view)
    };
    let encoding = if rng.flip() {
        HostEncoding::CommandBuffer
    } else {
        HostEncoding::Direct
    };
    let mut buttons = vec![A, B];
    for _ in 0..4 {
        buttons.push(if rng.flip() { A } else { B });
    }
    exercise(&src, encoding, &buttons);
}

// Keep the original seed stream stable. Split the edge cases across workers
// so a failing splice cannot prevent either rollback scenario from running.
fn generate_boundary(seed: u64) {
    let mut rng = Rng::new(seed);
    let encoding = if rng.flip() {
        HostEncoding::Direct
    } else {
        HostEncoding::CommandBuffer
    };
    let len = 2 + rng.range(5);
    if seed.is_multiple_of(3) {
        let init = (0..len)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let starts = ["-0.5", "-0.25", "-0.99", "-1.5", "0.5"];
        let start = starts[rng.range(starts.len())];
        let count = 1 + rng.range(len);
        let args = match rng.range(3) {
            0 => start.to_owned(),
            1 => format!("{start}, {count}"),
            _ => format!("{start}, {count}, 99"),
        };
        let op = format!("m.items.splice({args});");
        let src = numbers(&init, &op, "m.n++;", "<Text>{m.n}</Text>");
        return exercise(&src, encoding, &[A, B]);
    }

    let amount = 1 + rng.range(20);
    let slot = rng.range(len);
    let mut buttons = vec![A; 1 + rng.range(3)];
    let same_frame = if seed % 3 == 1 { 1 + rng.range(3) } else { 0 };
    let saves = "save(m);".repeat(same_frame);
    let expected = amount * (buttons.len() + same_frame);
    buttons.push(B);
    let src = format!(
        r#"
import {{defineApp, tx, buffer, Text, type Draft, type Focus, type Sub}} from "perceus-ui";
interface Model {{ n: number }}
const levels = buffer(Float32Array, {len});
function init(): Model {{ return {{n: 0}}; }}
const save = tx((m: Draft<Model>) => {{ m.n += {amount}; levels[{slot}] = m.n; }});
const fail = tx((m: Draft<Model>) => {{
    m.n = -1;
    levels[{slot}] = -1;
    throw new Error("rollback probe");
}});
function subscriptions(m: Focus<Model>, sub: Sub) {{
    sub.button("A", () => save(m));
    sub.button("B", () => {{ {saves}fail(m); }});
}}
function App(m: Focus<Model>) {{ return <Text>constant</Text>; }}
export default defineApp({{init, view: App, subscriptions, devAtomic: true}});
"#
    );
    eprintln!("encoding={encoding:?} buttons={buttons:?}\n{src}");
    let mut pair = DiffPair::build_and_mount(&src, true, encoding);
    for (i, button) in buttons.into_iter().enumerate() {
        let (opt, reference) = pair.tick(button, &format!("press {i} mask={button:#x}"));
        for out in [opt, reference] {
            assert!(out.did_step);
            assert_eq!(out.recovered_from_error, button == B, "{out:?}");
            if button == B {
                assert!(
                    out.step_error
                        .as_deref()
                        .is_some_and(|e| e.contains("rollback probe")),
                    "{out:?}"
                );
            }
        }
        pair.tick(0, "release");
    }
    // Neither backend may erase a committed write, even if both agree.
    let state = pair
        .opt
        .drv
        .capture_replacement_snapshot(&mut pair.opt.rt)
        .unwrap();
    let mut levels = vec!["0".to_owned(); len];
    levels[slot] = expected.to_string();
    assert_eq!(state.encoded_model, format!(r#"{{"n":{expected}}}"#));
    assert_eq!(
        state.workspaces_json.unwrap(),
        format!("[[{}]]", levels.join(","))
    );
}

// A single compiler abort or unbounded splice loop must not lose the other
// seeds. Re-enter just this test, draining its output while polling the child.
const WORKER: &str = "PUI_FUZZ_WORKER";
const SEED: &str = "PUI_FUZZ_SEED";

fn isolated(test: &str, seed: u64) -> Result<(), String> {
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("transactions::{test}")])
        .env(WORKER, "1")
        .env(SEED, seed.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start isolated UI fuzzer");
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || std::io::read_to_string(stdout).unwrap());
    let start = Instant::now();
    let timeout = Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let output = reader.join().unwrap();
    match status {
        Some(s) if s.success() && output.contains("1 passed") => Ok(()),
        Some(s) => Err(format!("worker exited with {s}\n{output}")),
        None => Err(format!("worker timed out after {timeout:?}\n{output}")),
    }
}

#[test]
fn generated_transactions() {
    run_seeds("generated_transactions", generate, 48);
}

#[test]
fn generated_boundaries() {
    run_seeds("generated_boundaries", generate_boundary, 24);
}

fn run_seeds(test: &str, worker: fn(u64), default_cases: u64) {
    if env::var_os(WORKER).is_some() {
        worker(env::var(SEED).unwrap().parse().unwrap());
        return;
    }
    let start = env::var(SEED)
        .ok()
        .map(|s| s.parse::<u64>().expect("invalid PUI_FUZZ_SEED"));
    let count = env::var("PUI_FUZZ_CASES")
        .map_or(if start.is_some() { 1 } else { default_cases }, |s| {
            s.parse::<u64>().expect("invalid PUI_FUZZ_CASES")
        });
    assert!(count > 0, "PUI_FUZZ_CASES must be positive");
    let mut failures = Vec::new();
    for offset in 0..count {
        let seed = start.unwrap_or(0).wrapping_add(offset);
        if let Err(error) = isolated(test, seed) {
            // Bound CI output. A single-seed replay always prints the full program.
            if failures.len() < 4 {
                eprintln!("{SEED}={seed}: {error}");
            }
            failures.push(seed);
        }
    }
    assert!(
        failures.is_empty(),
        "replay {test} with {SEED}=<seed>, failing seeds: {failures:?}"
    );
}

#[test]
fn splice_infinite_count() {
    if env::var_os(WORKER).is_none() {
        return isolated("splice_infinite_count", 0).unwrap();
    }
    let src = numbers("1,2,3", "m.items.splice(1, Infinity);", "m.n++;", VALUES);
    exercise(&src, HostEncoding::Direct, &[A]);
}

#[test]
fn recursive_model_check_terminates() {
    if env::var_os(WORKER).is_none() {
        return isolated("recursive_model_check_terminates", 0).unwrap();
    }
    let src = r#"
import { defineApp, Text, type Focus } from "perceus-ui";
interface Item { n: number; next: Item | null; }
interface Model { head: Item; }
function init(): Model { return {head: {n: 1, next: null}}; }
function App(m: Focus<Model>) { return <Text>{m.head.n}</Text>; }
export default defineApp({init, view: App});
"#;
    let entry = PathBuf::from("/virtual/app.tsx");
    let opts = UiCheckOptions {
        virtual_files: Some(BTreeMap::from([(entry.clone(), src.to_owned())])),
        strict_mode: true,
        ..UiCheckOptions::default()
    };
    // Either support recursive models or return diagnostics without aborting.
    let _ = check_ui_entry(&entry, &opts);
}
