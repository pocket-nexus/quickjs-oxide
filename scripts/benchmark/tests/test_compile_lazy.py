import itertools
import tempfile
import unittest
from pathlib import Path

from oxbench import compile_lazy as lazy
from oxbench.runner import load_workloads


class LazyProbeTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.stdout = self.root / "out"
        self.stderr = self.root / "err"
        self.stderr.touch()
        self.sample = dict(timed_out=False, exit_code=0, stdout=self.stdout, stderr=self.stderr)
        self.cases = lazy.workloads(self.root, None)

    def test_manifest_and_paired_order(self):
        self.assertEqual({lazy.order(i) for i in range(6)}, set(itertools.permutations(lazy.MODES)))
        programs = load_workloads(self.root / "manifest.json")
        self.assertEqual([w["case"] for w in programs], [w["case"] for w in self.cases])
        self.assertEqual(len({w["sha256"] for w in self.cases[:3]}), 1)
        self.assertEqual([w["expected"] for w in programs], ["0\n", "36\n", "131328\n", "36\n", "42\n"])
        self.assertGreater(self.cases[3]["bytes"], 1 << 20)
        self.assertEqual(Path(self.cases[-1]["source"]).read_text().count("function "), lazy.DEPTH)

    def test_admission_rejects_premature_or_repeated_compilation_and_retention(self):
        case = self.cases[1]

        def sample(premature=0, repeat=8, leak=0):
            phases = [0, premature, 8, repeat, 8, 8]
            rows = [f"{p} 10 512 10000 {n} {n*20} {n} {n*48} {leak if p == 'gc' else case['bytes']} 4 5 6 - -"
                    for p, n in zip(lazy.PHASES, phases)]
            self.stdout.write_text("\n".join(rows) + "\n")
            return lazy.admit(self.sample, "lazy", case)[0]

        self.assertEqual(sample(), "ok")
        self.assertEqual(sample(premature=1), "unexpected-work")
        self.assertEqual(sample(repeat=9), "unexpected-work")
        self.assertEqual(sample(leak=1), "unexpected-retention-or-recompile")
        self.stdout.write_text("compile 0\n")
        self.assertEqual(lazy.admit(self.sample, "lazy", case)[0], "missing-phase")
        self.stderr.write_text("error")
        self.assertEqual(sample(), "process-error")

    def test_plain_probe_cannot_claim_instrumentation(self):
        self.stdout.write_text("".join(f"{p} 1 - - - - - - - 10 20 30 40 50\n" for p in lazy.PHASES))
        status, rows = lazy.admit(self.sample, "base", self.cases[0])
        self.assertEqual(status, "ok")
        self.assertNotIn("full", rows["first"])
        self.assertEqual(lazy.admit(self.sample, "lazy", self.cases[0])[0], "invalid-metric")
