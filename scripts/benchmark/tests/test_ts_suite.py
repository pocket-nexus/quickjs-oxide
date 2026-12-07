"""Tests for the orthogonal TypeScript vs stripped-JS benchmark suite (`ts-suite`)."""

import json
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from oxbench import runner, ts_suite


def _node_major_version(node: str) -> int:
    try:
        res = subprocess.run([node, "--version"], capture_output=True, text=True, timeout=10, check=True)
        raw = res.stdout.strip().lstrip("v")
        return int(raw.split(".", 1)[0])
    except Exception:
        return 0


def _extract_class_field_counts(source: str) -> dict[str, int]:
    """Count ES2022 field declarations appearing before `constructor(` in each class."""
    counts: dict[str, int] = {}
    pattern = re.compile(r"\bclass\s+([A-Za-z0-9_]+)(?:<[^>]+>)?(?:\s+implements\s+[^{]+)?\s*\{")
    for match in pattern.finditer(source):
        cls_name = match.group(1)
        tail = source[match.end():]
        ctor_idx = tail.find("constructor(")
        header = tail[:ctor_idx] if ctor_idx != -1 else tail.split("}", 1)[0]
        fields = [
            line.strip()
            for line in header.splitlines()
            if line.strip() and not line.strip().startswith("//")
        ]
        counts[cls_name] = len(fields)
    return counts


class TsSuiteFairnessTests(unittest.TestCase):
    def test_all_cases_enforce_erasable_ts_fairness_invariants(self):
        cases = ts_suite.select_cases("all-f32")
        self.assertEqual(len(cases), 18)
        seen_names: set[str] = set()

        for case in cases:
            self.assertNotIn(case.case_name, seen_names)
            seen_names.add(case.case_name)
            self.assertEqual(ts_suite.infer_group(case.case_name), case.group)

            # Ban `const enum` / `enum` asymmetry and synthetic `Math.fround` handicaps.
            self.assertIsNone(re.search(r"\benum\b", case.ts_body), case.case_name)
            self.assertIsNone(re.search(r"\benum\b", case.js_body), case.case_name)
            self.assertIsNone(re.search(r"\bfround\b", case.ts_body), case.case_name)
            self.assertIsNone(re.search(r"\bfround\b", case.js_body), case.case_name)

            # Require 1:1 function, class, and ES2022 class-field parity between TS and JS.
            ts_fns = re.findall(r"\bfunction\s+([A-Za-z0-9_]+)", case.ts_body)
            js_fns = re.findall(r"\bfunction\s+([A-Za-z0-9_]+)", case.js_body)
            self.assertEqual(ts_fns, js_fns, f"function mismatch in {case.case_name}")

            ts_fields = _extract_class_field_counts(case.ts_body)
            js_fields = _extract_class_field_counts(case.js_body)
            self.assertEqual(ts_fields, js_fields, f"class field mismatch in {case.case_name}")


class TsSuiteBuildTests(unittest.TestCase):
    def test_group_selection_counts(self):
        self.assertEqual(len(ts_suite.select_cases("zero-tax")), 7)
        self.assertEqual(len(ts_suite.select_cases("structural")), 4)
        self.assertEqual(len(ts_suite.select_cases("polymorphic")), 4)
        self.assertEqual(len(ts_suite.select_cases("all")), 15)
        self.assertEqual(len(ts_suite.select_cases("f32")), 3)
        self.assertEqual(len(ts_suite.select_cases("all-f32")), 18)

    def test_build_ts_and_js_editions_share_cases_and_match_node_oracle(self):
        node = shutil.which("node")
        node_supports_ts = bool(node) and _node_major_version(node) >= 23
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            js_out = root / "js"
            ts_out = root / "ts"

            js_argv = ["build", "--edition", "js", "--group", "all-f32", "--smoke", "--output", str(js_out)]
            if node:
                js_argv.extend(["--oracle", node])
            self.assertEqual(ts_suite.main(js_argv), 0)

            ts_argv = ["build", "--edition", "ts", "--group", "all-f32", "--smoke", "--output", str(ts_out)]
            if node_supports_ts:
                ts_argv.extend(["--oracle", node])
            self.assertEqual(ts_suite.main(ts_argv), 0)

            js_workloads = runner.load_workloads(js_out / "manifest.json")
            ts_workloads = runner.load_workloads(ts_out / "manifest.json")
            self.assertEqual(len(js_workloads), 18)
            self.assertEqual(len(ts_workloads), 18)

            for jw, tw in zip(js_workloads, ts_workloads):
                self.assertEqual(jw["case"], tw["case"])
                self.assertEqual(jw["group"], tw["group"])
                self.assertEqual(jw["size"], tw["size"])
                self.assertEqual(jw["expected"], tw["expected"])
                self.assertTrue(jw["path"].endswith(".js"))
                self.assertTrue(tw["path"].endswith(".ts"))
                self.assertNotEqual(jw["sha256"], tw["sha256"])

    def test_build_default_group_excludes_opt_in_f32_cases(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "default_ts"
            self.assertEqual(
                ts_suite.main(["build", "--edition", "ts", "--smoke", "--output", str(out)]),
                0,
            )
            workloads = runner.load_workloads(out / "manifest.json")
            self.assertEqual(len(workloads), 15)
            self.assertTrue(all(not w["case"].startswith("ts-f32-") for w in workloads))

    def test_build_refuses_existing_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            existing = Path(directory) / "already"
            existing.mkdir()
            with self.assertRaises(FileExistsError):
                ts_suite.main(["build", "--edition", "ts", "--smoke", "--output", str(existing)])


class TsSuiteTableTests(unittest.TestCase):
    @staticmethod
    def _sample(case: str, engine: str, wall_ms: float, instr: int, status: str = "ok") -> dict:
        return {
            "case": case,
            "engine": engine,
            "status": status,
            "process_wall_ns": int(wall_ms * 1e6),
            "hardware_counters": {
                "values": {
                    "instructions_retired": int(instr),
                }
            },
        }

    def test_table_merges_memory_results_and_computes_per_group_geomeans(self):
        js_results = {
            "samples": [
                self._sample("ts-zero-richards", "qjs_js", 100.0, 200_000_000),
                self._sample("ts-zero-richards", "qjs_js", 100.0, 200_000_000),
                self._sample("ts-zero-crypto", "qjs_js", 80.0, 160_000_000),
                self._sample("ts-struct-nested-state", "qjs_js", 120.0, 240_000_000),
                self._sample("ts-poly-mixed-dispatch", "qjs_js", 90.0, 180_000_000),
            ]
        }
        ts_results = {
            "samples": [
                self._sample("ts-zero-richards", "qjs_ts", 99.0, 198_000_000),
                self._sample("ts-zero-richards", "qjs_ts", 99.0, 198_000_000),
                self._sample("ts-zero-crypto", "qjs_ts", 0.0, 0, status="wrong-output"),
                self._sample("ts-struct-nested-state", "qjs_ts", 54.0, 108_000_000),
                self._sample("ts-poly-mixed-dispatch", "qjs_ts", 90.9, 181_800_000),
            ]
        }
        mem_js = {
            "rows": [
                {
                    "program": "ts-zero-richards",
                    "kib": {"qjs_js": 4000},
                    "reports": {"qjs_js": {"collections": 2, "reserved_kib": 1024}},
                },
                {
                    "program": "ts-struct-nested-state",
                    "kib": {"qjs_js": 8000},
                    "reports": {"qjs_js": {"collections": 28, "reserved_kib": 4096}},
                },
                {
                    "program": "ts-poly-mixed-dispatch",
                    "kib": {"qjs_js": 4200},
                    "reports": {"qjs_js": {"collections": 1, "reserved_kib": 1024}},
                },
            ]
        }
        mem_ts = {
            "rows": [
                {
                    "program": "ts-zero-richards",
                    "kib": {"qjs_ts": 4000},
                    "reports": {"qjs_ts": {"collections": 2, "reserved_kib": 1024}},
                },
                {
                    "program": "ts-struct-nested-state",
                    "kib": {"qjs_ts": 4000},
                    "reports": {"qjs_ts": {"collections": 0, "reserved_kib": 512}},
                },
                {
                    "program": "ts-poly-mixed-dispatch",
                    "kib": {"qjs_ts": 4200},
                    "reports": {"qjs_ts": {"collections": 1, "reserved_kib": 1024}},
                },
            ]
        }

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            p_js = root / "js.json"
            p_ts = root / "ts.json"
            p_mem_js = root / "mem_js.json"
            p_mem_ts = root / "mem_ts.json"
            md = root / "summary.md"
            p_js.write_text(json.dumps(js_results))
            p_ts.write_text(json.dumps(ts_results))
            p_mem_js.write_text(json.dumps(mem_js))
            p_mem_ts.write_text(json.dumps(mem_ts))

            with mock.patch("builtins.print") as printed:
                rc = ts_suite.main(
                    [
                        "table",
                        str(p_js),
                        str(p_ts),
                        "--memory-results",
                        str(p_mem_js),
                        str(p_mem_ts),
                        "--reference",
                        "qjs_js",
                        "--markdown",
                        str(md),
                    ]
                )
            self.assertEqual(rc, 0)
            out = printed.call_args[0][0]
            self.assertEqual(md.read_text(), out + "\n")
            self.assertIn("| Workload | Group |", out)
            self.assertIn("qjs_js GC", out)
            self.assertIn("qjs_ts GC", out)
            self.assertIn("ts-struct-nested-state | structural", out)
            self.assertIn("×0.4500", out)
            self.assertIn("×0.500", out)
            self.assertIn("fail", out)
            self.assertIn("- `[zero-tax] qjs_ts / qjs_js` geomean:", out)
            self.assertIn("- `[structural] qjs_ts / qjs_js` geomean:", out)
            self.assertIn("- `[polymorphic] qjs_ts / qjs_js` geomean:", out)

    def test_table_zero_tax_gate_passes_and_fails(self):
        passing_js = {
            "samples": [
                self._sample("ts-zero-richards", "qjs_js", 100.0, 200_000_000),
                self._sample("ts-poly-mixed-dispatch", "qjs_js", 100.0, 200_000_000),
                self._sample("ts-struct-packed-cloud", "qjs_js", 100.0, 200_000_000),
            ]
        }
        passing_ts = {
            "samples": [
                self._sample("ts-zero-richards", "qjs_ts", 101.0, 203_000_000),  # 1.015 <= 1.02
                self._sample("ts-poly-mixed-dispatch", "qjs_ts", 100.0, 201_000_000),  # 1.005 <= 1.02
                self._sample("ts-struct-packed-cloud", "qjs_ts", 85.0, 170_000_000),
            ]
        }
        failing_ts = {
            "samples": [
                self._sample("ts-zero-richards", "qjs_ts", 105.0, 210_000_000),  # 1.050 > 1.02
                self._sample("ts-poly-mixed-dispatch", "qjs_ts", 100.0, 201_000_000),
                self._sample("ts-struct-packed-cloud", "qjs_ts", 85.0, 170_000_000),
            ]
        }

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            p_js = root / "js.json"
            p_pass = root / "ts_pass.json"
            p_fail = root / "ts_fail.json"
            p_js.write_text(json.dumps(passing_js))
            p_pass.write_text(json.dumps(passing_ts))
            p_fail.write_text(json.dumps(failing_ts))

            with mock.patch("builtins.print") as printed_pass:
                rc_pass = ts_suite.main(
                    ["table", str(p_js), str(p_pass), "--reference", "qjs_js", "--gate", "zero-tax"]
                )
            self.assertEqual(rc_pass, 0)
            self.assertIn("Gate `zero-tax` (at most ×1.0200): **pass**", printed_pass.call_args[0][0])

            with mock.patch("builtins.print") as printed_fail:
                rc_fail = ts_suite.main(
                    ["table", str(p_js), str(p_fail), "--reference", "qjs_js", "--gate", "zero-tax"]
                )
            self.assertEqual(rc_fail, 1)
            fail_out = printed_fail.call_args[0][0]
            self.assertIn("Gate `zero-tax` (at most ×1.0200): **fail**", fail_out)
            self.assertIn("ts-zero-richards (qjs_ts/qjs_js): instructions ×1.0500 > ×1.0200", fail_out)


if __name__ == "__main__":
    unittest.main()
