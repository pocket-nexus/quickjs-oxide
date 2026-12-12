#!/usr/bin/env python3
"""Locate Perceus proof obligations and optionally run isolated audit probes."""
import argparse
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[2]
FORMAL = ROOT / "tests/formal"
PROBES = FORMAL / "audit"
VALIDATOR = Path("core/src/bytecode/validate.rs")


def locate(path, pattern, name):
    declaration = re.compile(pattern + re.escape(name) + r"(?![\w.])")
    matches = [
        i for i, line in enumerate(path.read_text().splitlines(), 1)
        if declaration.search(line)
    ]
    if not matches:
        raise SystemExit(f"stale anchor: {path}::{name}")
    return f"{path.relative_to(ROOT)}:{','.join(map(str, matches))} {name}"


def index():
    coverage = tomllib.loads((FORMAL / "coverage.toml").read_text())
    model = ROOT / coverage["model"]
    seen = set()
    for item in coverage["obligation"]:
        key = item["id"]
        if key in seen or not (item["lean"] and item["rust"] and item["check"]):
            raise SystemExit(f"duplicate or incomplete obligation: {key}")
        seen.add(key)
        print(f"[{key}] {item['check']}")
        for name in item["lean"]:
            print(" ", locate(model, r"^(?:def|theorem|inductive|structure) ", name))
        for anchor in item["rust"]:
            path, name = anchor.split("::")
            print(" ", locate(ROOT / path, r"^\s*(?:pub(?:\(\w+\))? )?(?:const )?fn ", name))
    if not seen:
        raise SystemExit("empty obligation map")
    print(f"Located {len(seen)} obligations. Review the claims and premises manually.", flush=True)
    return model


def lean(model, tmp, probe):
    source = tmp / probe
    source.write_text(model.read_text() + "\n" + (PROBES / probe).read_text())
    run = ["--run"] if probe == "Join.lean" else []
    output = subprocess.check_output(
        ["lean", "-DwarningAsError=true", *run, source], cwd=ROOT, text=True
    )
    if "sorryAx" in output:
        raise SystemExit("unexpected sorryAx dependency")
    return output


def copy_workspace(tmp):
    # Include local Rust edits and new source files. Never patch the checkout.
    sources = [
        "Cargo.*", "rust-toolchain.toml", "src", "core", "regexp", "apps", "adapters",
        "conformance", "packages", "tests/main_thread_stack_probe.rs",
    ]
    files = subprocess.check_output(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *sources],
        cwd=ROOT,
    )
    for name in files.decode().split("\0"):
        if name and (ROOT / name).is_file():
            target = tmp / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, target)


def compare_join(model, tmp):
    rust = tmp / VALIDATOR
    if len(re.findall(r"^const STATE_\w+:", rust.read_text(), re.M)) != 11:
        raise SystemExit("Rust state domain changed, review the join probe")
    enum = model.read_text().partition("inductive OwnState11 where")[2].partition("deriving")[0]
    if len(re.findall(r"^\s*\|", enum, re.M)) != 11:
        raise SystemExit("Lean state domain changed, review the join probe")
    table = lean(model, tmp, "Join.lean")
    rust.with_name("join.txt").write_text(table)
    with rust.open("a") as file:
        file.write("\n" + (PROBES / "join.rs").read_text())
    result = subprocess.check_output(
        ["cargo", "test", "--offline", "--locked", "-p", "quickjs-oxide-core",
         "--target-dir", "target", "--lib", "formal_audit_join"],
        cwd=tmp, text=True,
    )
    print(result)
    if "test result: ok. 1 passed;" not in result:
        raise SystemExit("Rust join probe did not run exactly once")
    print("join_state and joinState11 agree on 242 inputs.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--join", action="store_true", help="compare Rust and Lean join tables")
    parser.add_argument("--witnesses", action="store_true", help="elaborate model counterexamples")
    parser.add_argument("--runtime", action="store_true", help="run opt-in Rust observations")
    parser.add_argument("--gc-stress", action="store_true", help="enable gc-stress for --runtime")
    args = parser.parse_args()
    if args.gc_stress and not args.runtime:
        parser.error("--gc-stress requires --runtime")
    model = index()
    with tempfile.TemporaryDirectory(prefix="oxide-audit-") as directory:
        tmp = Path(directory)
        if args.witnesses:
            print(lean(model, tmp, "Witnesses.lean"))
            print("Lean admitted the model witnesses. Rust reachability is a separate question.")
        if args.runtime or args.join:
            copy_workspace(tmp)
        if args.runtime:
            (tmp / "tests").mkdir(exist_ok=True)
            shutil.copyfile(PROBES / "observations.rs", tmp / "tests/formal_observations.rs")
            features = ["--features", "gc-stress"] if args.gc_stress else []
            subprocess.run(
                ["cargo", "test", "--offline", "--locked", "-p", "quickjs-oxide",
                 "--target-dir", "target", "--test", "formal_observations", *features,
                 "--", "--test-threads=1", "--nocapture"],
                cwd=tmp, check=True,
            )
        if args.join:
            compare_join(model, tmp)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        if error.stdout:
            print(error.stdout)
        raise SystemExit(error.returncode)
