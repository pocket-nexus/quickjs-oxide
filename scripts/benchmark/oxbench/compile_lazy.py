"""Source loading, first call and reuse. Diagnostics only, in fresh processes.

The base has no instrumentation. Candidate eager/lazy share a single binary.
The separate run manifest is for uninstrumented qjs and hardware counters.
"""
import argparse
import json
import statistics
from pathlib import Path

from .common import binary_metadata, digest, machine_metadata, run_sample
from .runner import load_workloads
from .suite import OCTANE, suite_driver

MODES = ("base", "eager", "lazy")
COLUMNS = ("ns", "preparsed", "preparsed_bytes", "full", "full_bytes", "generated",
           "instruction_bytes", "retained_source", "reserved_bytes", "debug_source",
           "live_instructions_bytes", "rss_kib", "peak_kib")
PHASES = ("compile", "load", "first", "repeat", "survivor", "gc")
COUNT = 512
DEPTH = 16


def order(iteration):
    """All six permutations in six repetitions, reversing adjacent rows."""
    n = (iteration // 2) % 3
    row = MODES[n:] + MODES[:n]
    return row[::-1] if iteration % 2 else row


def mixed(padding=0):
    bodies = [
        "const box = {value:x}; return box?.value + i;",
        "const first = [x, i]; let total = 0; for(let k=0;k<2;k++) total+=first[k]; return total;",
        "try { return /^雪/.test(`雪${i}`) ? i+x : -1; } finally { x = 0; }",
        "let y; { const z = x + i; y = z; } return y;",
    ]
    pad = "/*" + "a" * padding + "*/" if padding else ""
    functions = [f"function f{i}(x=1){{{pad}const i={i}; {bodies[i % len(bodies)]}}}"
                 for i in range(COUNT)]
    return "var fs = [\n" + ",\n".join(functions) + "\n];\n"


def workloads(directory, suite):
    """Freeze separate driver files and emit ordinary qjs programs for run."""
    cases, programs = [], []

    def emit(name, source, driver, result, count, used):
        path = directory / (name + ".js")
        calls = directory / (name + "-driver.js")
        path.write_text(source, encoding="utf-8")
        calls.write_text(driver + "answer;\n")
        cases.append(dict(case=name, source=str(path), driver=str(calls), sha256=digest(path),
                          driver_sha256=digest(calls), expected=result, bytes=path.stat().st_size,
                          count=count, used=used))
        if count:
            program = directory / (name + "-run.js")
            program.write_text(source + driver + "print(answer);\n", encoding="utf-8")
            programs.append(dict(case=name, path=str(program), sha256=digest(program),
                                 size=count, expected=str(result) + "\n"))

    functions = mixed()
    for name, k in [("mixed-cold", 0), ("mixed-few", 8), ("mixed-all", COUNT), ("retention", 8)]:
        driver = f"var answer=0; for (var k=0;k<{k};k++) answer+=fs[k](1);\n"
        emit(name, mixed(2048) if name == "retention" else functions, driver,
             k * (k + 1) // 2, COUNT, k)
    body = "return x+1;"
    for i in reversed(range(1, DEPTH)):
        body = f"return function f{i}(){{{body}}};"
    emit("deep", f"var fs = [function f0(x){{{body}}}];\n",
         "var answer = fs[0](41)" + "()" * (DEPTH - 1) + ";\n", 42, DEPTH, DEPTH)
    if suite:
        item, = load_workloads(suite, cases=["octane-code-load"])
        text = Path(item["path"]).read_text()
        suffix = suite_driver("octane", "code-load", OCTANE["code-load"][1])
        if not text.endswith(suffix):
            raise ValueError("expected the pinned CodeLoad fixed-work driver")
        # One Closure + jQuery pair per entry. Both check the salted eval.
        emit("code-load-pair", text[:-len(suffix)] + "\nsetupCodeLoad();\n",
             "runCodeLoadClosure(); runCodeLoadJQuery(); var answer=salt%2;\n", 0, None, None)
        programs.append(item)  # unchanged 120+120 work for the CLI runs
    manifest = {"metadata": {"workloads": {"workloads": programs}}}
    (directory / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return cases


def admit(sample, mode, case):
    if sample["timed_out"]:
        return "timeout", {}
    if sample["exit_code"] or Path(sample["stderr"]).read_bytes():
        return "process-error", {}
    lines = Path(sample["stdout"]).read_text().splitlines()
    phases = [p for p in PHASES if p != "survivor" or case["count"]]
    rows = {}
    if len(lines) != len(phases):
        return "missing-phase", {}
    for line, phase in zip(lines, phases):
        fields = line.split()
        if len(fields) != len(COLUMNS) + 1 or fields[0] != phase:
            return "invalid-row", rows
        values = {}
        for key, token in zip(COLUMNS, fields[1:]):
            if mode == "base" and key in COLUMNS[1:8]:
                if token != "-":
                    return "unexpected-counters", rows
                continue
            if token == "-" and key in ("rss_kib", "peak_kib"):
                continue
            if not token.isdecimal():
                return "invalid-metric", rows
            values[key] = int(token)
        if phase in PHASES[:4] and not values["ns"]:
            return "invalid-time", rows
        rows[phase] = values
    if case["count"] and mode != "base":
        for p in PHASES:
            w = rows[p]
            expected = case["count"] if mode == "eager" else (
                0 if p in ("compile", "load") else case["used"])
            if (w["preparsed"] != case["count"] or w["full"] != expected or
                    w["generated"] != expected or not w["preparsed_bytes"] or
                    bool(w["instruction_bytes"]) != bool(expected) or
                    (expected == case["count"] and w["preparsed_bytes"] != w["full_bytes"])):
                return "unexpected-work", rows
            held = case["bytes"] if expected < case["count"] and p != "gc" else 0
            if w["retained_source"] != held:
                return "unexpected-retention-or-recompile", rows
        if any(
                rows["repeat"][k] != rows["first"][k] for k in COLUMNS[1:8]):
            return "unexpected-retention-or-recompile", rows
    return "ok", rows


def report(output, samples, cases, warm):
    lines = ["# Source phases", "",
             f"Medians in ns. Repeat includes {warm} driver executions. Work is cumulative, excluding roots.",
             "Heap and debug bytes are separate observations and can overlap. RSS is in KiB.", "",
             "|Input|Mode|Phase|ns|Summary n/B|Full n/B|Generated n/B|Held input B|Heap B|Debug B|RSS|",
             "|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|"]
    for case in cases:
        for mode in MODES:
            batch = [s for s in samples if (s["case"], s["mode"]) == (case["case"], mode)]
            if any(s["status"] != "ok" for s in batch):
                lines.append(f"|{case['case']}|{mode}|FAILED|")
                continue
            for phase in batch[0]["rows"]:
                values = {k: statistics.median(s["rows"][phase][k] for s in batch)
                          if all(k in s["rows"][phase] for s in batch) else "—" for k in COLUMNS}
                lines.append(f"|{case['case']}|{mode}|{phase}|" + (
                    "{ns}|{preparsed}/{preparsed_bytes}|{full}/{full_bytes}|{generated}/{instruction_bytes}|"
                    "{retained_source}|{reserved_bytes}|{debug_source}|{rss_kib}|").format(**values))
    (output / "summary.md").write_text("\n".join(lines) + "\n")


def main(argv=None):
    parser = argparse.ArgumentParser(prog="bench.py compile lazy", description=__doc__)
    parser.add_argument("--base", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--suite", type=Path, help="full suite build manifest to include CodeLoad")
    parser.add_argument("--repeat", type=int, default=6)
    parser.add_argument("--warm", type=int, default=8)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    if min(args.repeat, args.warm) < 1:
        parser.error("repeat and warm must be positive")
    probes = {"base": binary_metadata(args.base.resolve()),
              "candidate": binary_metadata(args.candidate.resolve())}
    for name, tag in [("base", "plain"), ("candidate", "counters")]:
        if probes[name]["version"]["stdout"] != "oxide-lazy-probe 1 " + tag:
            parser.error(f"expected the {tag} lazy probe for {name}")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    (output / "raw").mkdir()
    cases = workloads(output, args.suite)
    metadata = dict(machine=machine_metadata(), probes=probes, workloads=cases, warm=args.warm,
                    repeat=args.repeat, runner_sha256=digest(__file__))
    (output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    samples = []
    with (output / "samples.jsonl").open("w") as journal:
        for case in cases:
            for i in range(args.repeat):
                for mode in order(i):
                    probe = probes["base" if mode == "base" else "candidate"]
                    if (digest(probe["path"]) != probe["sha256"] or digest(case["source"]) != case["sha256"]
                            or digest(case["driver"]) != case["driver_sha256"]):
                        raise ValueError("probe or input changed")
                    cmd = [probe["path"], mode, case["source"], case["driver"], str(case["expected"]),
                           str(args.warm), "retain" if case["count"] else "teardown"]
                    prefix = output / "raw" / f"{case['case']}-{mode}-{i}"
                    sample = run_sample(cmd, output, prefix, 120)
                    status, rows = admit(sample, mode, case)
                    sample.update(case=case["case"], mode=mode, repetition=i, status=status, rows=rows)
                    samples.append(sample)
                    journal.write(json.dumps(sample) + "\n")
                    journal.flush()
    report(output, samples, cases, args.warm)
    print(output / "summary.md")
    return int(any(s["status"] != "ok" for s in samples))
