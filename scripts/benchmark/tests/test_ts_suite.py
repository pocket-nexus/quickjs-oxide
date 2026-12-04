"""Tests for the paired TypeScript / JavaScript V8-v7 suite (`ts-suite`)."""

import json
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from oxbench import runner, ts_suite


class TsSuiteBuildTests(unittest.TestCase):
    def test_build_ts_and_js_editions_share_cases_and_expected_outputs(self):
        node = shutil.which("node")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            js_out = root / "js"
            ts_out = root / "ts"

            js_argv = ["build", "--edition", "js", "--smoke", "--output", str(js_out)]
            if node:
                js_argv.extend(["--oracle", node])
            self.assertEqual(ts_suite.main(js_argv), 0)
            self.assertEqual(
                ts_suite.main(["build", "--edition", "ts", "--smoke", "--output", str(ts_out)]),
                0,
            )

            js_workloads = runner.load_workloads(js_out / "manifest.json")
            ts_workloads = runner.load_workloads(ts_out / "manifest.json")
            self.assertEqual(len(js_workloads), 8)
            self.assertEqual(len(ts_workloads), 8)

            for jw, tw in zip(js_workloads, ts_workloads):
                self.assertEqual(jw["case"], tw["case"])
                self.assertEqual(jw["size"], tw["size"])
                self.assertEqual(jw["expected"], tw["expected"])
                self.assertTrue(jw["path"].endswith(".js"))
                self.assertTrue(tw["path"].endswith(".ts"))
                self.assertNotEqual(jw["sha256"], tw["sha256"])

    def test_build_refuses_existing_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            existing = Path(directory) / "already"
            existing.mkdir()
            with self.assertRaises(FileExistsError):
                ts_suite.main(["build", "--edition", "ts", "--smoke", "--output", str(existing)])

    def test_build_memory_group_matches_node_oracle(self):
        node = shutil.which("node")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            js_out = root / "mem_js"
            ts_out = root / "mem_ts"

            js_argv = ["build", "--edition", "js", "--group", "memory", "--smoke", "--output", str(js_out)]
            if node:
                js_argv.extend(["--oracle", node])
            self.assertEqual(ts_suite.main(js_argv), 0)
            self.assertEqual(
                ts_suite.main(
                    ["build", "--edition", "ts", "--group", "memory", "--smoke", "--output", str(ts_out)]
                ),
                0,
            )

            js_workloads = runner.load_workloads(js_out / "manifest.json")
            ts_workloads = runner.load_workloads(ts_out / "manifest.json")
            self.assertEqual([w["case"] for w in js_workloads], [
                "ts-mem-packed-cloud",
                "ts-mem-nested-state",
                "ts-mem-particle-sim",
            ])
            self.assertEqual(len(ts_workloads), 3)
            for jw, tw in zip(js_workloads, ts_workloads):
                self.assertEqual(jw["expected"], tw["expected"])


class TsSuiteTableTests(unittest.TestCase):
    def test_table_merges_results_and_computes_geomeans(self):
        def sample(case, engine, wall_ms, instr, footprint_bytes, status="ok"):
            return {
                "case": case,
                "engine": engine,
                "status": status,
                "process_wall_ns": int(wall_ms * 1e6),
                "hardware_counters": {
                    "values": {
                        "instructions_retired": int(instr),
                        "peak_memory_footprint": int(footprint_bytes),
                    }
                },
            }

        js_results = {
            "samples": [
                sample("ts-v8-richards", "base_js", 100.0, 200_000_000, 4096 * 1024),
                sample("ts-v8-richards", "base_js", 100.0, 200_000_000, 4096 * 1024),
                sample("ts-v8-richards", "cand_js", 98.0, 198_000_000, 4096 * 1024),
                sample("ts-v8-richards", "cand_js", 98.0, 198_000_000, 4096 * 1024),
                sample("ts-v8-crypto", "base_js", 80.0, 160_000_000, 4096 * 1024),
                sample("ts-v8-crypto", "cand_js", 0.0, 0, 0, status="wrong-output"),
            ]
        }
        ts_results = {
            "samples": [
                sample("ts-v8-richards", "cand_ts", 80.0, 150_000_000, 2048 * 1024),
                sample("ts-v8-richards", "cand_ts", 80.0, 150_000_000, 2048 * 1024),
                sample("ts-v8-crypto", "cand_ts", 60.0, 120_000_000, 2048 * 1024),
                sample("ts-v8-crypto", "cand_ts", 60.0, 120_000_000, 2048 * 1024),
            ]
        }

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            p_js = root / "js.json"
            p_ts = root / "ts.json"
            md = root / "summary.md"
            p_js.write_text(json.dumps(js_results))
            p_ts.write_text(json.dumps(ts_results))

            with mock.patch("builtins.print") as printed:
                rc = ts_suite.main(
                    [
                        "table",
                        str(p_js),
                        str(p_ts),
                        "--reference",
                        "base_js",
                        "--markdown",
                        str(md),
                    ]
                )
            self.assertEqual(rc, 0)
            out = printed.call_args[0][0]
            self.assertEqual(md.read_text(), out + "\n")
            self.assertIn("ts-v8-richards", out)
            self.assertIn("×0.8000", out)
            self.assertIn("×0.7500", out)
            self.assertIn("×0.500", out)
            self.assertIn("fail", out)
            self.assertIn("`cand_ts / base_js` geomean:", out)


if __name__ == "__main__":
    unittest.main()
