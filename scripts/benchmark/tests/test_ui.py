"""Unit tests for the Perceus-UI cross-framework benchmark suite (`bench.py ui`)."""

import tempfile
import unittest
from pathlib import Path

from oxbench import ui
from oxbench.common import ROOT


def _find_ui_binaries_if_built() -> tuple[Path, Path] | None:
    try:
        qjs, qjsc = ui._find_ui_binaries()
    except FileNotFoundError:
        return None
    # Verify the found binaries were compiled with `--features ui`
    import subprocess
    probe = subprocess.run([str(qjsc), "ui", "--help"], capture_output=True, text=True, check=False)
    if probe.returncode != 0:
        return None
    return qjs, qjsc


class UiBenchmarkSuiteTests(unittest.TestCase):
    def test_case_selection_counts_and_pinned_control_bundles(self):
        # 7 frameworks (perceus-ui + 6 controls):
        # - applications: 3 * 7 = 21
        # - operations: 9 * 7 = 63
        # - cold-start: 1 * 7 = 7
        # - ablations: 5 pairs = 10
        self.assertEqual(len(ui.select_cases("applications")), 21)
        self.assertEqual(len(ui.select_cases("operations")), 63)
        self.assertEqual(len(ui.select_cases("cold-start")), 7)
        self.assertEqual(len(ui.select_cases("ablations")), 10)
        self.assertEqual(len(ui.select_cases("all")), 101)

        controls = ui.load_control_versions()
        self.assertEqual(set(controls.keys()), set(ui.CONTROLS))
        for name, meta in controls.items():
            bundle = ui._verify_control_bundle(name, meta)
            self.assertTrue(bundle.is_file(), f"missing bundle for {name}")
            self.assertGreater(meta["minifiedBytes"], 1000)

    def test_smoke_build_verifies_cross_framework_flat_host_checksum_parity(self):
        bins = _find_ui_binaries_if_built()
        if bins is None:
            self.skipTest("qjs/qjsc with `--features ui` not yet built in target/")
        qjs, qjsc = bins
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "ui-smoke"
            manifest = ui.build_workloads(out, group="all", smoke=True, qjs=qjs, qjsc=qjsc)
            items = manifest["metadata"]["workloads"]["workloads"]
            self.assertEqual(len(items), 101)
            self.assertTrue((out / "manifest.json").is_file())

            by_workload: dict[tuple[str, str], set[str]] = {}
            for item in items:
                self.assertTrue(Path(item["path"]).name.endswith(".oxc"))
                by_workload.setdefault((item["group"], item["workload"]), set()).add(item["checksum"])
            for key, checksums in by_workload.items():
                self.assertEqual(len(checksums), 1, f"divergent FlatBufferUiHost checksums for {key}: {checksums}")

    def test_memory_report_parser_and_release_gate_table(self):
        sample_report = """\
gc: 0 collections, total pause 0.0 ms, p50 0.000 ms, p99 0.000 ms, max 0.000 ms, live 0 KiB, reserved 62 KiB
memory            live  capacity          used      reserved
objects            205       205       4.0 KiB       5.1 KiB
packed              12        16       1.5 KiB       2.0 KiB
strings            281       281      11.0 KiB      20.2 KiB
values             860      1004       6.5 KiB       8.1 KiB
heap reserved: 64.0 KiB; threshold 1024.0 KiB; budget 1024.0 KiB; cap none
gc: 0 collections, 0 records and 0.0 KiB freed, live 0.0 KiB
"""
        parsed = ui._parse_memory_report(sample_report)
        self.assertEqual(parsed["gc_collections"], 0)
        self.assertEqual(parsed["freed_bytes"], 0)
        self.assertEqual(parsed["live_bytes"], 23 * 1024)
        self.assertEqual(parsed["reserved_bytes"], 64 * 1024)

        fake_results = {
            "metadata": {
                "workloads": [
                    {"case": "ui-app-hero-perceus-ui", "group": "applications", "workload": "hero", "variant": "perceus-ui"},
                    {"case": "ui-app-hero-solid", "group": "applications", "workload": "hero", "variant": "solid"},
                    {"case": "ui-app-hero-vue-vapor", "group": "applications", "workload": "hero", "variant": "vue-vapor"},
                    {"case": "ui-app-hero-octane", "group": "applications", "workload": "hero", "variant": "octane"},
                    {"case": "ui-app-hero-preact", "group": "applications", "workload": "hero", "variant": "preact"},
                    {"case": "ui-app-hero-react", "group": "applications", "workload": "hero", "variant": "react"},
                    {"case": "ui-app-hero-svelte", "group": "applications", "workload": "hero", "variant": "svelte"},
                    {"case": "ui-op-create-100-perceus-ui", "group": "operations", "workload": "create-100", "variant": "perceus-ui"},
                    {"case": "ui-op-create-100-solid", "group": "operations", "workload": "create-100", "variant": "solid"},
                    {"case": "ui-exp-dirty-off", "group": "ablations", "workload": "dirty-bits", "variant": "exp-dirty-off"},
                    {"case": "ui-exp-dirty-on", "group": "ablations", "workload": "dirty-bits", "variant": "exp-dirty-on"},
                ]
            },
            "samples": [
                {"case": "ui-app-hero-perceus-ui", "status": "ok", "process_wall_ns": 10_000_000,
                 "hardware_counters": {"values": {"instructions": 4_000_000}}},
                {"case": "ui-app-hero-solid", "status": "ok", "process_wall_ns": 30_000_000,
                 "hardware_counters": {"values": {"instructions": 12_000_000}}},
                {"case": "ui-app-hero-vue-vapor", "status": "ok", "process_wall_ns": 34_000_000,
                 "hardware_counters": {"values": {"instructions": 14_000_000}}},
                {"case": "ui-app-hero-octane", "status": "ok", "process_wall_ns": 36_000_000,
                 "hardware_counters": {"values": {"instructions": 15_000_000}}},
                {"case": "ui-app-hero-preact", "status": "ok", "process_wall_ns": 42_000_000,
                 "hardware_counters": {"values": {"instructions": 18_000_000}}},
                {"case": "ui-app-hero-react", "status": "ok", "process_wall_ns": 65_000_000,
                 "hardware_counters": {"values": {"instructions": 28_000_000}}},
                {"case": "ui-app-hero-svelte", "status": "ok", "process_wall_ns": 35_000_000,
                 "hardware_counters": {"values": {"instructions": 14_500_000}}},
                {"case": "ui-op-create-100-perceus-ui", "status": "ok", "process_wall_ns": 12_000_000,
                 "hardware_counters": {"values": {"instructions": 5_000_000}}},
                {"case": "ui-op-create-100-solid", "status": "ok", "process_wall_ns": 25_000_000,
                 "hardware_counters": {"values": {"instructions": 10_000_000}}},
                {"case": "ui-exp-dirty-off", "status": "ok", "process_wall_ns": 20_000_000,
                 "hardware_counters": {"values": {"instructions": 8_000_000}}},
                {"case": "ui-exp-dirty-on", "status": "ok", "process_wall_ns": 8_000_000,
                 "hardware_counters": {"values": {"instructions": 3_000_000}}},
            ],
        }
        md, passed = ui.evaluate_and_format_table(
            fake_results,
            controls_meta=ui.load_control_versions(),
            image_sizes={
                "ui-app-hero-perceus-ui": {"oxc_bytes": 4100, "styles_bytes": 320, "shipped_bytes": 4420},
                "ui-app-hero-solid": {"minified_js_bytes": 26765, "oxc_bytes": 16200, "shipped_bytes": 16200},
            },
            gc_report={"ui-app-hero-perceus-ui": {"gc_collections": 0, "freed_bytes": 0, "live_bytes": 18000, "reserved_bytes": 65536, "max_pause_ms": 0.0}},
            gate="release",
        )
        self.assertTrue(passed, md)
        self.assertIn("×0.333", md)
        self.assertIn("×0.500", md)
        self.assertIn("solid-js@", md)
        self.assertIn("Release gates", md)


if __name__ == "__main__":
    unittest.main()
