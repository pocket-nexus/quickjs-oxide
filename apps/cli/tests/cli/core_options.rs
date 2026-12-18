//! The core's options of `qjs` beyond QuickJS's: disassembly, the heap cap,
//! the stress collector and the reports.

use std::path::PathBuf;
use std::process::{Command, Output};

fn script(name: &str, source: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("qjs-core-options-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(name);
    std::fs::write(&path, source).unwrap();
    path
}

fn qjs(options: &[&str], name: &str, source: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_qjs"))
        .args(options)
        .arg(script(name, source))
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn a_dropped_feature_is_an_early_syntax_error() {
    let output = qjs(&[], "with.js", "print('before'); with ({}) {}");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stdout), "");
    assert!(
        text(&output.stderr).starts_with("SyntaxError: with statements are not supported\n"),
        "{}",
        text(&output.stderr)
    );
}

#[test]
fn disassemble_prints_every_unit() {
    let output = qjs(
        &["--disassemble"],
        "dis.js",
        "function f(a) { return a + 1; }",
    );
    assert!(output.status.success());
    let listing = text(&output.stdout);
    assert!(listing.contains("f: params 1"), "{listing}");
    assert!(listing.contains("AddI"), "{listing}");
}

#[test]
fn the_heap_cap_turns_into_an_out_of_memory_error() {
    let output = qjs(
        &["--heap-cap-mib", "8"],
        "cap.js",
        "var keep = []; for (var i = 0; ; i++) keep[i] = { i: i };",
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stderr), "InternalError: out of memory\n");
}

#[test]
fn gc_stress_needs_the_feature() {
    let output = qjs(&["--gc-stress=1"], "stress.js", "print(1)");
    if cfg!(feature = "gc-stress") {
        assert!(output.status.success());
        assert_eq!(text(&output.stdout), "1\n");
    } else {
        assert_eq!(output.status.code(), Some(2));
        assert!(text(&output.stderr).contains("gc-stress"));
    }
}

#[test]
fn the_reports_go_to_stderr_at_exit() {
    let output = qjs(
        &[
            "--gc-stats",
            "--memory-report",
            "--min-heap-mib",
            "1",
            "--gc-growth",
            "1.5",
        ],
        "reports.js",
        "var keep = []; for (var i = 0; i < 100000; i++) keep.push({ i }); print(keep.length);",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "100000\n");
    let stderr = text(&output.stderr);
    assert!(stderr.contains("gc: "), "{stderr}");
    assert!(stderr.contains("objects"), "{stderr}");
    assert!(stderr.contains("heap reserved"), "{stderr}");
}

#[test]
fn ic_stats_needs_the_feature() {
    let output = qjs(&["--ic-stats"], "ic.js", "print(1)");
    if cfg!(feature = "ic-stats") {
        assert!(output.status.success());
        assert!(text(&output.stderr).contains("mono hits"));
    } else {
        assert_eq!(output.status.code(), Some(2));
        assert!(text(&output.stderr).contains("ic-stats"));
    }
}

#[test]
fn low_memory_preserves_explicit_limits_in_either_order() {
    for args in [
        [
            "--low-memory",
            "--min-heap-kib",
            "2048",
            "--gc-growth",
            "0.5",
            "--compact-frag-pct",
            "0",
        ],
        [
            "--compact-frag-pct",
            "0",
            "--gc-growth",
            "0.5",
            "--min-heap-kib",
            "2048",
            "--low-memory",
        ],
    ] {
        let output = qjs(
            &[&args[..], &["--memory-report"]].concat(),
            "low.js",
            "print(6 * 7)",
        );
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert_eq!(text(&output.stdout), "42\n");
        let report = text(&output.stderr);
        assert!(report.contains("budget 2048.0 KiB"), "{report}");
        assert!(report.contains("registers: 512 high-water"), "{report}");
    }
    let output = qjs(
        &["--stack-limit", "32", "--low-memory"],
        "limited.js",
        "function f(n) { return n ? f(n - 1) + 1 : 0 } print(f(200))",
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("stack overflow"),
        "{}",
        text(&output.stderr)
    );
}

#[test]
fn low_memory_reports_the_empty_realm_and_handles_an_impossible_heap() {
    let output = qjs(
        &["--low-memory", "--memory-report", "-q"],
        "quit.js",
        "print(0)",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(text(&output.stdout).is_empty());
    assert!(text(&output.stderr).contains("heap reserved:"));
    for extra in [&[][..], &["-q"]] {
        let output = qjs(
            &[&["--heap-cap-mib", "0"][..], extra].concat(),
            "tiny.js",
            "print(1)",
        );
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(text(&output.stderr), "InternalError: out of memory\n");
    }
}

#[test]
fn gc_percentiles_include_collections_during_initialization() {
    for extra in [&["-q"][..], &[]] {
        let output = qjs(
            &[
                &["--low-memory", "--min-heap-kib", "0", "--gc-stats"][..],
                extra,
            ]
            .concat(),
            "startup-pauses.js",
            "print(1)",
        );
        let stderr = text(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let line = stderr.lines().find(|s| s.starts_with("gc: ")).unwrap();
        let count: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        assert!(count > 0, "{line}");
        assert!(line.contains(&format!(", {count} samples,")), "{line}");
        assert!(line.contains("p95 "), "{line}");
    }
}

#[test]
fn low_memory_observes_the_same_globals_and_async_iteration() {
    let source = r#"
        const names = Reflect.ownKeys(globalThis).map(String);
        print(names.join(","));
        if (!delete globalThis.DataView || "DataView" in globalThis) throw "delete";
        Object.defineProperty(globalThis, "Map", {value: 41});
        const d = Object.getOwnPropertyDescriptor(globalThis, "ArrayBuffer");
        if (d.value !== ArrayBuffer || !d.configurable || !d.writable || d.enumerable)
            throw "descriptor";
        if (new ArrayBuffer(8).byteLength !== 8) throw "constructor";
        (async () => {
            for await (const value of [Promise.resolve(1)]) print(Map + value);
        })();
    "#;
    let normal = qjs(&[], "normal-realm.js", source);
    let low = qjs(&["--low-memory"], "small-realm.js", source);
    for output in [&normal, &low] {
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert!(
            text(&output.stdout).ends_with("\n42\n"),
            "{}",
            text(&output.stdout)
        );
    }
    assert_eq!(text(&normal.stdout), text(&low.stdout));
}

#[test]
fn low_memory_checks_numeric_options() {
    for (flag, value) in [
        ("--compact-frag-pct", "101"),
        ("--compact-frag-pct", "-1"),
        ("--gc-growth", "0"),
        ("--gc-growth", "NaN"),
        ("--gc-growth", "inf"),
        ("--min-heap-kib", "18446744073709551615"),
        ("--heap-cap-mib", "18446744073709551615"),
    ] {
        let output = qjs(&[flag, value], "options.js", "print('unexpected')");
        assert_eq!(output.status.code(), Some(2), "{flag} {value}");
        assert!(
            text(&output.stderr).contains("invalid value"),
            "{}",
            text(&output.stderr)
        );
        assert!(text(&output.stdout).is_empty());
    }
}
