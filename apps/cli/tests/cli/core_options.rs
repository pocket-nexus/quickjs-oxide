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
fn a_tiny_cap_reports_oom_instead_of_panicking_during_startup() {
    for args in [&["--heap-cap-mib", "0"][..], &["--heap-cap-mib", "0", "-q"]] {
        let output = qjs(args, "startup-oom.js", "print('unreachable')");
        assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
        assert_eq!(text(&output.stderr), "InternalError: out of memory\n");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn small_heap_errors_during_host_setup_and_script_loading_use_the_oom_diagnostic() {
    // A 48 KiB two-byte string, still below the Windows command-line limit.
    let argument = "中".repeat(24 << 10);
    let path = script("constant-oom.js", &format!("'{}'", "x".repeat(64 << 10)));
    let filename = path.to_str().unwrap();
    for args in [
        &["-e", "print('unreachable')", argument.as_str()][..],
        &[filename],
        &["--disassemble", filename],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_qjs"))
            .args(["--low-memory", "--heap-cap-kib", "96"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(text(&output.stderr), "InternalError: out of memory\n");
    }
}

#[test]
fn compact_growth_and_low_memory_fit_the_same_small_heap() {
    for flag in ["--compact-growth", "--low-memory"] {
        let output = qjs(
            &[flag, "--heap-cap-kib", "160", "--memory-report"],
            "small-heap.js",
            "const p = { x: 40, y: 2 }; print(p.x + p.y)",
        );
        assert!(output.status.success(), "{}", text(&output.stderr));
        assert_eq!(text(&output.stdout), "42\n");
        assert!(text(&output.stderr).contains("cap 160.0 KiB"));
    }
}

#[test]
fn low_memory_uses_lazy_builtins_without_an_extra_flag() {
    let output = qjs(
        &["--low-memory", "--heap-cap-kib", "96"],
        "lazy-builtins.js",
        "print(Math.abs(-42))",
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stdout), "42\n");
}

#[test]
fn explicit_builtin_policy_overrides_the_preset_in_either_order() {
    let functions = |args: &[&str]| {
        let output = qjs(
            &[args, &["-q", "--memory-report"]].concat(),
            "builtin-count.js",
            "",
        );
        let report = text(&output.stderr);
        assert!(output.status.success(), "{report}");
        report
            .lines()
            .find(|line| line.starts_with("functions"))
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<usize>()
            .unwrap()
    };
    let eager = functions(&[]);
    let lazy = functions(&["--low-memory"]);
    assert!(lazy < eager);
    assert_eq!(functions(&["--compact-growth"]), eager);
    assert_eq!(functions(&["--lazy-builtins"]), lazy);
    assert_eq!(functions(&["--low-memory", "--no-lazy-builtins"]), eager);
    assert_eq!(functions(&["--no-lazy-builtins", "--low-memory"]), eager);
}

#[test]
fn explicit_gc_settings_override_the_preset_in_either_order() {
    for args in [
        [
            "--low-memory",
            "--min-heap-kib",
            "2048",
            "--gc-growth",
            "0.75",
        ],
        [
            "--min-heap-kib",
            "2048",
            "--gc-growth",
            "0.75",
            "--low-memory",
        ],
    ] {
        let output = qjs(
            &[&args[..], &["-q", "--memory-report"]].concat(),
            "empty.js",
            "print('unreachable')",
        );
        let report = text(&output.stderr);
        assert!(output.status.success(), "{report}");
        assert!(output.stdout.is_empty());
        assert!(report.contains("budget 2048.0 KiB"), "{report}");
    }
}

#[test]
fn heap_options_reject_overflow_and_invalid_growth_factors() {
    let too_large = usize::MAX.to_string();
    for (flag, value) in [
        ("--gc-growth", "inf"),
        ("--gc-growth", "NaN"),
        ("--gc-growth", "0"),
        ("--gc-growth", "-1"),
        ("--heap-cap-mib", &too_large),
        ("--heap-cap-kib", &too_large),
        ("--min-heap-mib", &too_large),
        ("--min-heap-kib", &too_large),
    ] {
        let output = qjs(&[flag, value], "bad-option.js", "print('unreachable')");
        assert_eq!(output.status.code(), Some(2), "{flag} {value}");
        assert!(text(&output.stderr).contains("invalid value"));
        assert!(output.stdout.is_empty());
    }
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

#[cfg(feature = "local-rc-stats")]
#[test]
fn local_rc_is_explicit_and_reports_only_on_request() {
    let source = "function f(){let x={};x=null;return 17}print(f())";
    for (mode, expected) in [
        ("off", 0),
        ("shadow", 0),
        ("release", usize::from(!cfg!(feature = "register-stress"))),
    ] {
        let output = qjs(
            &[&format!("--local-rc={mode}"), "--local-rc-stats"],
            "ownership.js",
            source,
        );
        assert!(output.status.success(), "{output:?}");
        assert_eq!(text(&output.stdout).trim(), "17");
        assert!(
            text(&output.stderr).contains(&format!("retired={expected}")),
            "{output:?}"
        );
    }
    let invalid = qjs(&["--local-rc=maybe"], "ownership.js", source);
    assert!(!invalid.status.success());
}
