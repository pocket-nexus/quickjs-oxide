"""Unit tests for the Perceus-UI benchmark suite (`bench.py ui`)."""

import json
import shutil
import tempfile
import unittest
from pathlib import Path

from oxbench import ui


def _find_js_ts_oracle() -> list[str] | None:
    bun = shutil.which("bun") or "/Users/eric/.vite-plus/bin/bun"
    if Path(bun).is_file():
        return [bun]
    node = shutil.which("node")
    if node:
        return [node]
    return None


class UiBenchmarkSuiteTests(unittest.TestCase):
    def test_case_selection_counts(self):
        self.assertEqual(len(ui.select_cases("applications")), 12)
        self.assertEqual(len(ui.select_cases("operations")), 32)
        self.assertEqual(len(ui.select_cases("ablations")), 8)
        self.assertEqual(len(ui.select_cases("all")), 52)

    def test_smoke_build_verifies_cross_framework_scene_checksum_parity(self):
        oracle = _find_js_ts_oracle()
        if oracle is None:
            self.skipTest("no JS/TS oracle (bun or node) available")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "ui-smoke"
            manifest = ui.build_workloads(out, group="all", smoke=True, oracle_cmd=oracle)
            items = manifest["metadata"]["workloads"]["workloads"]
            self.assertEqual(len(items), 52)
            self.assertTrue((out / "manifest.json").is_file())

            by_workload: dict[tuple[str, str], set[str]] = {}
            for item in items:
                if item["group"] in ("applications", "operations"):
                    by_workload.setdefault((item["group"], item["workload"]), set()).add(item["checksum"])
            for key, checksums in by_workload.items():
                self.assertEqual(len(checksums), 1, f"divergent scene checksums for {key}: {checksums}")

    def test_table_and_release_gate_evaluation(self):
        fake_results = {
            "metadata": {
                "workloads": [
                    {"case": "ui-app-hero-perceus-ui", "group": "applications", "workload": "hero", "variant": "perceus-ui"},
                    {"case": "ui-app-hero-signals", "group": "applications", "workload": "hero", "variant": "signals"},
                    {"case": "ui-app-hero-vapor", "group": "applications", "workload": "hero", "variant": "vapor"},
                    {"case": "ui-app-hero-vdom", "group": "applications", "workload": "hero", "variant": "vdom"},
                    {"case": "ui-op-create-100-perceus-ui", "group": "operations", "workload": "create-100", "variant": "perceus-ui"},
                    {"case": "ui-op-create-100-signals", "group": "operations", "workload": "create-100", "variant": "signals"},
                    {"case": "ui-exp-dirty-off", "group": "ablations", "workload": "dirty-bits", "variant": "exp-dirty-off"},
                    {"case": "ui-exp-dirty-on", "group": "ablations", "workload": "dirty-bits", "variant": "exp-dirty-on"},
                ]
            },
            "samples": [
                {"case": "ui-app-hero-perceus-ui", "status": "ok", "process_wall_ns": 10_000_000,
                 "hardware_counters": {"values": {"instructions": 4_000_000}}},
                {"case": "ui-app-hero-signals", "status": "ok", "process_wall_ns": 30_000_000,
                 "hardware_counters": {"values": {"instructions": 12_000_000}}},
                {"case": "ui-app-hero-vapor", "status": "ok", "process_wall_ns": 34_000_000,
                 "hardware_counters": {"values": {"instructions": 14_000_000}}},
                {"case": "ui-app-hero-vdom", "status": "ok", "process_wall_ns": 55_000_000,
                 "hardware_counters": {"values": {"instructions": 24_000_000}}},
                {"case": "ui-op-create-100-perceus-ui", "status": "ok", "process_wall_ns": 12_000_000,
                 "hardware_counters": {"values": {"instructions": 5_000_000}}},
                {"case": "ui-op-create-100-signals", "status": "ok", "process_wall_ns": 25_000_000,
                 "hardware_counters": {"values": {"instructions": 10_000_000}}},
                {"case": "ui-exp-dirty-off", "status": "ok", "process_wall_ns": 20_000_000,
                 "hardware_counters": {"values": {"instructions": 8_000_000}}},
                {"case": "ui-exp-dirty-on", "status": "ok", "process_wall_ns": 8_000_000,
                 "hardware_counters": {"values": {"instructions": 3_000_000}}},
            ],
        }
        md, passed = ui.evaluate_and_format_table(
            fake_results,
            image_sizes={"ui-app-hero-perceus-ui": 4200, "ui-app-hero-signals": 11000},
            gc_report={"ui-app-hero-perceus-ui": {"gc_collections": 0, "live_bytes": 12000}},
            gate="release",
        )
        self.assertTrue(passed, md)
        self.assertIn("×0.333", md)
        self.assertIn("×0.500", md)
        self.assertIn("Release gates", md)


if __name__ == "__main__":
    unittest.main()
