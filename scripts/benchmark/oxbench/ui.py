"""Perceus-UI cross-framework comparison, operations, cold-start, and ablation benchmarks.

Subcommands:
  bench.py ui build --output DIR [--qjs PATH] [--qjsc PATH] [--group GROUP] [--smoke]
  bench.py ui table RESULTS_JSON [--gate release] [--max-update-ratio 0.5] [--max-mount-ratio 0.7]
  bench.py ui sweep --qjs PATH [--qjsc PATH] --output DIR [--repeat N] [--smoke] [--gate release]
"""
from __future__ import annotations

import argparse
import contextlib
import io
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

from . import runner
from .common import ROOT, binary_metadata, digest, machine_metadata

CONTROLS = ("solid", "vue-vapor", "octane", "preact", "react", "svelte")
FRAMEWORKS = ("perceus-ui", *CONTROLS)
GROUPS = ("applications", "operations", "cold-start", "ablations", "all")

MOUNT_WORKLOADS = frozenset({"create-100", "create-1000", "replace-all", "cold-hero"})
UPDATE_WORKLOADS = frozenset({
    "hero",
    "stats",
    "music",
    "update-10th",
    "select-row",
    "swap-rows",
    "remove-row",
    "append-100",
    "clear-rows",
})

CONTROLS_DIR = ROOT / "scripts" / "benchmark" / "fixtures" / "ui-controls"
VERSIONS_JSON_PATH = CONTROLS_DIR / "VERSIONS.json"


@dataclass(frozen=True)
class UiCase:
    case_name: str
    group: str
    workload: str
    variant: str
    iterations: int
    smoke_iterations: int
    kind: str  # "pui-app" | "control" | "ablation-pui" | "ablation-ts"
    build_flags: tuple[str, ...] = ()


def load_control_versions() -> dict:
    data = json.loads(VERSIONS_JSON_PATH.read_text())
    return data["controls"]


def _verify_control_bundle(control: str, meta: dict) -> Path:
    bundle_path = CONTROLS_DIR / meta["bundle"]
    if not bundle_path.is_file():
        raise FileNotFoundError(f"missing prebuilt control bundle: {bundle_path}")
    actual_sha = digest(bundle_path)
    if actual_sha != meta["sha256"]:
        raise ValueError(
            f"control bundle {control} SHA-256 drift: expected {meta['sha256']}, got {actual_sha}"
        )
    return bundle_path


def _find_ui_binaries(
    qjs: Path | None = None,
    qjsc: Path | None = None,
) -> tuple[Path, Path]:
    exe_suffix = ".exe" if os.name == "nt" else ""
    candidates_dir = []
    if qjs is not None:
        candidates_dir.append(qjs.resolve().parent)
    if qjsc is not None:
        candidates_dir.append(qjsc.resolve().parent)
    candidates_dir.extend([
        ROOT / "target" / "release",
        ROOT / "target" / "debug",
    ])

    resolved_qjs = qjs.resolve() if qjs is not None else None
    resolved_qjsc = qjsc.resolve() if qjsc is not None else None

    if resolved_qjs is None:
        for d in candidates_dir:
            cand = d / f"qjs{exe_suffix}"
            if cand.is_file():
                resolved_qjs = cand.resolve()
                break
    if resolved_qjsc is None:
        for d in candidates_dir:
            cand = d / f"qjsc{exe_suffix}"
            if cand.is_file():
                resolved_qjsc = cand.resolve()
                break

    if resolved_qjs is None or not resolved_qjs.is_file():
        raise FileNotFoundError("qjs binary with `ui` feature not found; pass --qjs PATH")
    if resolved_qjsc is None or not resolved_qjsc.is_file():
        raise FileNotFoundError("qjsc binary with `ui` feature not found; pass --qjsc PATH")
    return resolved_qjs, resolved_qjsc


# ---------------------------------------------------------------------------
# Real Perceus-UI v1 `.tsx` Sources (compiled via `qjsc ui build --strict`)
# ---------------------------------------------------------------------------

def _perceus_hero_tsx(frames: int) -> str:
    return f"""\
import {{ For, Text, View, cx, defineApp, tx, type Draft, type Focus, type Sub }} from "perceus-ui";

interface ServiceCard {{
  id: number;
  name: string;
  loadPct: number;
  online: boolean;
}}

interface HeroModel {{
  ticks: number;
  highContrast: boolean;
  powerMode: number;
  fps: number;
  heapKb: number;
  cards: ServiceCard[];
}}

const TARGET_FRAMES = {frames};

export const init = (): HeroModel => ({{
  ticks: 0,
  highContrast: false,
  powerMode: 1,
  fps: 60,
  heapKb: 144,
  cards: [
    {{ id: 1, name: "Compositor", loadPct: 28, online: true }},
    {{ id: 2, name: "Planner", loadPct: 14, online: true }},
    {{ id: 3, name: "Telemetry", loadPct: 36, online: true }},
    {{ id: 4, name: "AudioDSP", loadPct: 22, online: false }},
    {{ id: 5, name: "TouchBus", loadPct: 19, online: true }},
    {{ id: 6, name: "PowerPMIC", loadPct: 11, online: true }},
  ],
}});

export const stepHero = tx((m: Draft<HeroModel>) => {{
  const f = m.ticks + 1;
  m.ticks = f;
  if ((f & 7) === 0) {{
    m.highContrast = !m.highContrast;
  }}
  const pm = (f >> 2) % 3;
  m.powerMode = pm;
  m.fps = pm === 0 ? 30 : 60;
  m.heapKb = 144 + ((f * 3) % 16);
  const idx = f % 6;
  const c = m.cards[idx]!;
  const nextOnline = (f & 3) === 0 ? !c.online : c.online;
  c.online = nextOnline;
  c.loadPct = nextOnline ? 10 + ((c.loadPct + 7 + (f & 3)) % 85) : 0;
}});

function subscriptions(m: Focus<HeroModel>, sub: Sub) {{
  if (m.ticks < TARGET_FRAMES) {{
    sub.frame(() => stepHero(m));
  }}
}}

function HeroApp(m: Focus<HeroModel>) {{
  return (
    <View class={{cx("w-full h-full p-4 flex-col gap-3", m.highContrast ? "bg-black" : "bg-slate-950")}}>
      <View class="flex-row items-center justify-between">
        <Text class="text-lg font-bold text-white">{{`Hero #${{m.ticks}} · ${{m.fps}}fps`}}</Text>
        <Text class={{cx("text-xs font-bold", m.powerMode === 2 ? "text-emerald-400" : "text-slate-400")}}>
          {{`Heap ${{m.heapKb}}KB · Mode ${{m.powerMode}}`}}
        </Text>
      </View>
      <View class="flex-col gap-2">
        <For each={{m.cards}} key={{(c) => c.id}}>
          {{(c) => (
            <View class={{cx("px-3 py-2 rounded-lg flex-row items-center justify-between", c.online ? "bg-slate-900" : "bg-slate-800")}}>
              <Text class="text-sm font-bold text-white">{{c.name}}</Text>
              <Text class={{cx("text-xs", c.online ? "text-emerald-400" : "text-slate-400")}}>{{`${{c.loadPct}}%`}}</Text>
            </View>
          )}}
        </For>
      </View>
    </View>
  );
}}

export default defineApp({{ init, view: HeroApp, subscriptions }});
"""


def _perceus_stats_tsx(frames: int) -> str:
    return f"""\
import {{ For, Text, View, cx, defineApp, tx, type Draft, type Focus, type Sub }} from "perceus-ui";

interface TelemetryChannel {{
  id: number;
  sample: number;
  hot: boolean;
}}

interface StatsModel {{
  ticks: number;
  alerts: number;
  peak: number;
  channels: TelemetryChannel[];
}}

const TARGET_FRAMES = {frames};

export const init = (): StatsModel => {{
  const channels: TelemetryChannel[] = [];
  for (let i = 0; i < 16; i++) {{
    channels.push({{ id: i + 1, sample: 250 + i * 20, hot: false }});
  }}
  return {{ ticks: 0, alerts: 0, peak: 550, channels }};
}};

export const stepStats = tx((m: Draft<StatsModel>) => {{
  const f = m.ticks + 1;
  m.ticks = f;
  const idx = (f * 5) % 16;
  const ch = m.channels[idx]!;
  const nextSample = 200 + ((ch.sample + 29 + f) % 700);
  const nextHot = nextSample >= 750;
  if (!ch.hot && nextHot) {{
    m.alerts = m.alerts + 1;
  }} else if (ch.hot && !nextHot) {{
    m.alerts = m.alerts - 1;
  }}
  ch.sample = nextSample;
  ch.hot = nextHot;
  if (nextSample > m.peak) {{
    m.peak = nextSample;
  }}
}});

function subscriptions(m: Focus<StatsModel>, sub: Sub) {{
  if (m.ticks < TARGET_FRAMES) {{
    sub.frame(() => stepStats(m));
  }}
}}

function StatsApp(m: Focus<StatsModel>) {{
  return (
    <View class="w-full h-full p-3 flex-col gap-2 bg-slate-950">
      <View class="flex-row items-center justify-between">
        <Text class="text-base font-bold text-white">{{`Telemetry T${{m.ticks}}`}}</Text>
        <Text class={{cx("text-xs font-bold", m.alerts > 0 ? "text-amber-400" : "text-emerald-400")}}>
          {{`Alerts:${{m.alerts}} Peak:${{m.peak}}`}}
        </Text>
      </View>
      <View class="flex-col gap-1">
        <For each={{m.channels}} key={{(ch) => ch.id}}>
          {{(ch) => (
            <View class={{cx("px-2 py-1 rounded flex-row items-center justify-between", ch.hot ? "bg-amber-900" : "bg-slate-900")}}>
              <Text class="text-xs text-slate-300">{{`CH-${{ch.id}}`}}</Text>
              <Text class="text-xs font-bold text-white">{{`${{ch.sample}}mV`}}</Text>
            </View>
          )}}
        </For>
      </View>
    </View>
  );
}}

export default defineApp({{ init, view: StatsApp, subscriptions }});
"""


def _perceus_music_tsx(frames: int) -> str:
    return f"""\
import {{ For, Text, View, cx, defineApp, tx, type Draft, type Focus, type Sub }} from "perceus-ui";

interface TrackItem {{
  id: number;
  title: string;
  liked: boolean;
}}

interface MusicModel {{
  ticks: number;
  playing: boolean;
  elapsedSec: number;
  activeTrackId: number;
  volume: number;
  tracks: TrackItem[];
}}

const TARGET_FRAMES = {frames};

export const init = (): MusicModel => {{
  const tracks: TrackItem[] = [];
  for (let i = 0; i < 10; i++) {{
    tracks.push({{ id: i + 1, title: `Track-${{i + 1}}`, liked: (i & 1) === 0 }});
  }}
  return {{ ticks: 0, playing: true, elapsedSec: 0, activeTrackId: 1, volume: 65, tracks }};
}};

export const stepMusic = tx((m: Draft<MusicModel>) => {{
  const f = m.ticks + 1;
  m.ticks = f;
  m.elapsedSec = m.elapsedSec + 1;
  if (f % 15 === 0) {{
    m.playing = !m.playing;
  }}
  if (f % 9 === 0) {{
    m.activeTrackId = (m.activeTrackId % 10) + 1;
  }}
  m.volume = 40 + ((f * 3) % 50);
  if (f % 5 === 0) {{
    const idx = (f * 3) % 10;
    const item = m.tracks[idx]!;
    item.liked = !item.liked;
  }}
}});

function subscriptions(m: Focus<MusicModel>, sub: Sub) {{
  if (m.ticks < TARGET_FRAMES) {{
    sub.frame(() => stepMusic(m));
  }}
}}

function MusicApp(m: Focus<MusicModel>) {{
  return (
    <View class="w-full h-full p-4 flex-col gap-2 bg-slate-950">
      <View class="flex-row items-center justify-between">
        <Text class="text-base font-bold text-emerald-400">
          {{m.playing ? `PLAY ${{m.elapsedSec}}s` : `PAUSE ${{m.elapsedSec}}s`}}
        </Text>
        <Text class="text-xs text-slate-400">{{`Track #${{m.activeTrackId}} · Vol ${{m.volume}}`}}</Text>
      </View>
      <View class="flex-col gap-1">
        <For each={{m.tracks}} key={{(tr) => tr.id}}>
          {{(tr) => (
            <View class={{cx("px-3 py-1.5 rounded flex-row items-center justify-between", tr.id === m.activeTrackId ? "bg-emerald-900" : "bg-slate-900")}}>
              <Text class="text-xs font-bold text-white">{{`${{tr.id}}. ${{tr.title}}`}}</Text>
              <Text class={{cx("text-xs", tr.liked ? "text-amber-400" : "text-slate-400")}}>
                {{tr.liked ? "LIKED" : "NONE"}}
              </Text>
            </View>
          )}}
        </For>
      </View>
    </View>
  );
}}

export default defineApp({{ init, view: MusicApp, subscriptions }});
"""


def _perceus_op_tsx(op: str, rounds: int) -> str:
    if op in ("create-100", "create-1000"):
        n = 1000 if op == "create-1000" else 100
        init_count = 0
        target_ticks = 2 * rounds - 1
        step_body = f"""\
  const t = m.ticks + 1;
  m.ticks = t;
  if ((t & 1) === 1) {{
    for (let i = 0; i < {n}; i++) {{
      const id = m.nextId + i;
      m.rows.push({{ id, score: (id * 13) % 1000 }});
    }}
    m.nextId = m.nextId + {n};
  }} else {{
    m.rows.clear();
    m.selectedId = 0;
  }}"""
    elif op == "replace-all":
        init_count = 100
        target_ticks = rounds
        step_body = """\
  m.ticks = m.ticks + 1;
  m.rows.clear();
  for (let i = 0; i < 100; i++) {
    const id = m.nextId + i;
    m.rows.push({ id, score: (id * 13) % 1000 });
  }
  m.nextId = m.nextId + 100;"""
    elif op == "update-10th":
        init_count = 100
        target_ticks = rounds
        step_body = """\
  m.ticks = m.ticks + 1;
  const len = m.rows.length;
  for (let i = 0; i < len; i += 10) {
    const r = m.rows[i]!;
    r.score = r.score + 7;
  }"""
    elif op == "select-row":
        init_count = 100
        target_ticks = rounds
        step_body = """\
  const r = m.ticks + 1;
  m.ticks = r;
  m.selectedId = m.rows[(r * 17) % m.rows.length]!.id;"""
    elif op == "swap-rows":
        init_count = 100
        target_ticks = rounds
        step_body = """\
  m.ticks = m.ticks + 1;
  m.rows.swap(1, 98);"""
    elif op == "remove-row":
        init_count = 100 + rounds
        target_ticks = rounds
        step_body = """\
  const r = m.ticks + 1;
  m.ticks = r;
  const idx = (r * 7) % m.rows.length;
  m.rows.removeAt(idx);"""
    elif op == "append-100":
        init_count = 100
        target_ticks = 2 * rounds - 1
        step_body = """\
  const t = m.ticks + 1;
  m.ticks = t;
  if ((t & 1) === 1) {
    for (let i = 0; i < 100; i++) {
      const id = m.nextId + i;
      m.rows.push({ id, score: (id * 13) % 1000 });
    }
    m.nextId = m.nextId + 100;
  } else {
    m.rows.truncate(100);
  }"""
    elif op == "clear-rows":
        init_count = 100
        target_ticks = 2 * rounds - 1
        step_body = """\
  const t = m.ticks + 1;
  m.ticks = t;
  if ((t & 1) === 1) {
    m.rows.clear();
    m.selectedId = 0;
  } else {
    for (let i = 0; i < 100; i++) {
      const id = m.nextId + i;
      m.rows.push({ id, score: (id * 13) % 1000 });
    }
    m.nextId = m.nextId + 100;
  }"""
    else:
        raise ValueError(f"unknown operations benchmark: {op}")

    return f"""\
import {{ For, Text, View, cx, defineApp, tx, type Draft, type Focus, type Sub }} from "perceus-ui";

interface OpRow {{
  id: number;
  score: number;
}}

interface OpModel {{
  ticks: number;
  nextId: number;
  selectedId: number;
  rows: OpRow[];
}}

const TARGET_TICKS = {target_ticks};

export const init = (): OpModel => {{
  const rows: OpRow[] = [];
  for (let i = 0; i < {init_count}; i++) {{
    const id = i + 1;
    rows.push({{ id, score: (id * 13) % 1000 }});
  }}
  return {{
    ticks: 0,
    nextId: {init_count + 1},
    selectedId: 0,
    rows,
  }};
}};

export const stepOp = tx((m: Draft<OpModel>) => {{
{step_body}
}});

function subscriptions(m: Focus<OpModel>, sub: Sub) {{
  if (m.ticks < TARGET_TICKS) {{
    sub.frame(() => stepOp(m));
  }}
}}

function OpApp(m: Focus<OpModel>) {{
  return (
    <View class="w-full h-full p-2 flex-col gap-1 bg-slate-950">
      <Text class="text-xs font-bold text-slate-400">{{`Rows:${{m.rows.length}} Sel:${{m.selectedId}}`}}</Text>
      <View class="flex-col gap-0.5">
        <For each={{m.rows}} key={{(r) => r.id}}>
          {{(r) => (
            <View class={{cx("px-2 py-1 rounded flex-row items-center justify-between", r.id === m.selectedId ? "bg-blue-800" : "bg-slate-900")}}>
              <Text class="text-xs text-white">{{`R${{r.id}}:${{r.score}}`}}</Text>
            </View>
          )}}
        </For>
      </View>
    </View>
  );
}}

export default defineApp({{ init, view: OpApp, subscriptions }});
"""


def _perceus_workload_tsx(workload: str, iterations: int) -> str:
    if workload == "cold-hero":
        return _perceus_hero_tsx(0)
    if workload == "hero":
        return _perceus_hero_tsx(iterations)
    if workload == "stats":
        return _perceus_stats_tsx(iterations)
    if workload == "music":
        return _perceus_music_tsx(iterations)
    return _perceus_op_tsx(workload, iterations)


# ---------------------------------------------------------------------------
# Stage A Deciding Experiments #2 and #3 (Direct TypeScript on `FlatBufferUiHost`)
#   - `scalar-write`: Spread-with-reuse (`ReuseSpreadLit`) vs direct slot write (`SetPackedSlot`)
#   - `dynamic-text`: Retaining native host call (`setTextRetaining`) vs E3 non-retaining (`setText`)
# ---------------------------------------------------------------------------

def _ablation_ts_source(variant: str, iterations: int) -> str:
    if variant in ("exp-write-spread", "exp-write-slot"):
        body = (
            "function stepModel(m: CounterState, d: number): CounterState {\n"
            "  return { ...m, a: m.a + d, b: m.b + (d & 3), ticks: m.ticks + 1 };\n"
            "}\n"
            if variant == "exp-write-spread"
            else
            "function stepModel(m: CounterState, d: number): CounterState {\n"
            "  m.a = m.a + d;\n"
            "  m.b = m.b + (d & 3);\n"
            "  m.ticks = m.ticks + 1;\n"
            "  return m;\n"
            "}\n"
        )
        return f"""\
declare const ui: any;
declare function print(s: string): void;

interface CounterState {{
  a: number;
  b: number;
  c: number;
  d: number;
  e: number;
  f: number;
  ticks: number;
}}

{body}

function run(): void {{
  const node = ui.createNode(1);
  ui.insertBefore(1, node, 0);
  let state: CounterState = {{ a: 10, b: 20, c: 30, d: 40, e: 50, f: 60, ticks: 0 }};
  for (let i = 1; i <= {iterations}; i++) {{
    state = stepModel(state, (i & 7) + 1);
  }}
  ui.setText(node, `${{state.a}}:${{state.b}}:${{state.ticks}}`);
  print(`checksum=${{ui.checksumHex()}} ops=${{ui.ops()}}`);
}}
run();
"""
    if variant in ("exp-text-retaining", "exp-text-borrow"):
        call_fn = "ui.setTextRetaining" if variant == "exp-text-retaining" else "ui.setText"
        return f"""\
declare const ui: any;
declare function print(s: string): void;

function run(): void {{
  const node = ui.createNode(1);
  ui.insertBefore(1, node, 0);
  for (let i = 1; i <= {iterations}; i++) {{
    {call_fn}(node, `Frame #${{i}} · ${{100 + (i % 90)}} fps · ${{140 + (i & 15)}} KB`);
  }}
  print(`checksum=${{ui.checksumHex()}} ops=${{ui.ops()}}`);
}}
run();
"""
    raise ValueError(f"unknown TS ablation variant: {variant}")


# ---------------------------------------------------------------------------
# Case Matrix (`applications`, `operations`, `cold-start`, `ablations`)
# ---------------------------------------------------------------------------

def all_cases() -> list[UiCase]:
    cases: list[UiCase] = []

    app_specs = (
        ("hero", 300, 16),
        ("stats", 400, 16),
        ("music", 300, 16),
    )
    for app_name, full_n, smoke_n in app_specs:
        for fw in FRAMEWORKS:
            cases.append(UiCase(
                case_name=f"ui-app-{app_name}-{fw}",
                group="applications",
                workload=app_name,
                variant=fw,
                iterations=full_n,
                smoke_iterations=smoke_n,
                kind="pui-app" if fw == "perceus-ui" else "control",
            ))

    op_specs = (
        ("create-100", 12, 2),
        ("create-1000", 4, 1),
        ("replace-all", 16, 2),
        ("update-10th", 80, 5),
        ("select-row", 120, 6),
        ("swap-rows", 81, 5),
        ("remove-row", 40, 5),
        ("append-100", 12, 2),
        ("clear-rows", 15, 2),
    )
    for op_name, full_n, smoke_n in op_specs:
        for fw in FRAMEWORKS:
            cases.append(UiCase(
                case_name=f"ui-op-{op_name}-{fw}",
                group="operations",
                workload=op_name,
                variant=fw,
                iterations=full_n,
                smoke_iterations=smoke_n,
                kind="pui-app" if fw == "perceus-ui" else "control",
            ))

    for fw in FRAMEWORKS:
        cases.append(UiCase(
            case_name=f"ui-cold-hero-{fw}",
            group="cold-start",
            workload="cold-hero",
            variant=fw,
            iterations=0,
            smoke_iterations=0,
            kind="pui-app" if fw == "perceus-ui" else "control",
        ))

    pui_ablations = (
        ("exp-perceus-off", "perceus", "hero", 400, 20, ("--no-perceus",)),
        ("exp-perceus-on", "perceus", "hero", 400, 20, ()),
        ("exp-dirty-off", "dirty-bits", "stats", 600, 24, ("--no-dirty-bits",)),
        ("exp-dirty-on", "dirty-bits", "stats", 600, 24, ()),
        ("exp-host-cmdbuf", "host-encoding", "stats", 600, 24, ("--backend", "cmdbuf")),
        ("exp-host-direct", "host-encoding", "stats", 600, 24, ("--backend", "direct")),
    )
    for name, pair, base_wk, full_n, smoke_n, flags in pui_ablations:
        cases.append(UiCase(
            case_name=f"ui-{name}",
            group="ablations",
            workload=pair,
            variant=name,
            iterations=full_n,
            smoke_iterations=smoke_n,
            kind=f"ablation-pui:{base_wk}",
            build_flags=flags,
        ))

    ts_ablations = (
        ("exp-write-spread", "scalar-write", 50000, 200),
        ("exp-write-slot", "scalar-write", 50000, 200),
        ("exp-text-retaining", "dynamic-text", 6000, 60),
        ("exp-text-borrow", "dynamic-text", 6000, 60),
    )
    for name, pair, full_n, smoke_n in ts_ablations:
        cases.append(UiCase(
            case_name=f"ui-{name}",
            group="ablations",
            workload=pair,
            variant=name,
            iterations=full_n,
            smoke_iterations=smoke_n,
            kind="ablation-ts",
        ))

    return cases


def select_cases(group: str) -> list[UiCase]:
    if group not in GROUPS:
        raise ValueError(f"unknown ui benchmark group: {group}")
    cases = all_cases()
    if group == "all":
        return cases
    return [c for c in cases if c.group == group]


def _extract_checksum(stdout: str) -> str:
    match = re.search(r"checksum=(0x[0-9a-f]{16})", stdout)
    if not match:
        raise ValueError(f"missing checksum in workload output: {stdout!r}")
    return match.group(1)


def _extract_ops(stdout: str) -> int:
    match = re.search(r"ops=(\d+)", stdout)
    return int(match.group(1)) if match else 0


def _run_qjs_flat_host(qjs: Path, oxc_path: Path, extra_args: list[str] | None = None) -> subprocess.CompletedProcess:
    env = {**os.environ, "OXIDE_UI_FLAT_HOST": "1"}
    cmd = [str(qjs), *(extra_args or []), str(oxc_path)]
    return subprocess.run(
        cmd,
        env=env,
        capture_output=True,
        text=True,
        timeout=90,
        check=False,
    )


def _compile_perceus_ui_case(
    qjsc: Path,
    src_dir: Path,
    out_oxc: Path,
    tsx_source: str,
    extra_flags: tuple[str, ...] = (),
) -> tuple[dict[str, int], int]:
    src_dir.mkdir(parents=True, exist_ok=True)
    entry_tsx = src_dir / "app.tsx"
    dist_dir = src_dir / "dist"
    entry_tsx.write_text(tsx_source)

    cmd = [str(qjsc), "ui", "build", "--strict", *extra_flags, "-o", str(dist_dir), str(entry_tsx)]
    res = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, timeout=60, check=False)
    if res.returncode != 0:
        raise RuntimeError(
            f"qjsc ui build failed for {out_oxc.name} (exit {res.returncode}):\n{res.stderr}\n{res.stdout}"
        )
    shutil.copyfile(dist_dir / "app.oxc", out_oxc)
    styles_json_path = dist_dir / "styles.json"
    sidecar_styles = out_oxc.with_suffix(".styles.json")
    shutil.copyfile(styles_json_path, sidecar_styles)
    styles_doc = json.loads(styles_json_path.read_text())
    style_entries = styles_doc.get("styles", styles_doc.get("entries", []))
    style_map = {
        entry["classes"]: int(entry["id"])
        for entry in style_entries
        if "classes" in entry and "id" in entry
    }
    return style_map, styles_json_path.stat().st_size


def _compile_control_case(
    qjsc: Path,
    src_dir: Path,
    out_oxc: Path,
    control_bundle_js: str,
    style_map: dict[str, int],
    workload: str,
    iterations: int,
) -> int:
    src_dir.mkdir(parents=True, exist_ok=True)
    wrapper_js = src_dir / "control_entry.js"
    style_json = json.dumps(style_map, separators=(",", ":"))
    full_js = (
        f"globalThis.__uiStyleMap={style_json};\n"
        f"{control_bundle_js}\n"
        f"globalThis.__runControlWorkload({json.dumps(workload)},{iterations});\n"
    )
    wrapper_js.write_text(full_js)
    minified_bytes = wrapper_js.stat().st_size

    cmd = [str(qjsc), "-o", str(out_oxc), str(wrapper_js)]
    res = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, timeout=60, check=False)
    if res.returncode != 0:
        raise RuntimeError(
            f"qjsc failed compiling control {out_oxc.name} (exit {res.returncode}):\n{res.stderr}"
        )
    return minified_bytes


def _compile_ts_ablation_case(
    qjsc: Path,
    src_dir: Path,
    out_oxc: Path,
    ts_source: str,
) -> None:
    src_dir.mkdir(parents=True, exist_ok=True)
    entry_ts = src_dir / "ablation.ts"
    entry_ts.write_text(ts_source)
    cmd = [str(qjsc), "--typescript", "-o", str(out_oxc), str(entry_ts)]
    res = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, timeout=60, check=False)
    if res.returncode != 0:
        raise RuntimeError(
            f"qjsc --typescript failed for {out_oxc.name} (exit {res.returncode}):\n{res.stderr}"
        )


def build_workloads(
    output: Path,
    group: str = "all",
    smoke: bool = False,
    qjs: Path | None = None,
    qjsc: Path | None = None,
) -> dict:
    output = output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    qjs_bin, qjsc_bin = _find_ui_binaries(qjs=qjs, qjsc=qjsc)
    cases = select_cases(group)
    controls_meta = load_control_versions()

    control_js_cache: dict[str, str] = {}
    for ctrl, meta in controls_meta.items():
        bundle_path = _verify_control_bundle(ctrl, meta)
        control_js_cache[ctrl] = bundle_path.read_text()

    build_scratch = output / "_build"
    build_scratch.mkdir()

    # Pre-populated by `perceus-ui` cases so all 6 controls share exact DCST style IDs.
    style_maps_by_workload: dict[tuple[str, str], dict[str, int]] = {}
    manifest_items: list[dict] = []
    checksums_by_workload: dict[tuple[str, str], dict[str, str]] = {}
    image_sizes: dict[str, dict[str, int]] = {}

    # Order Perceus-UI before controls within each workload so styleMap is compiled once.
    ordered_cases = sorted(
        cases,
        key=lambda c: (0 if c.variant == "perceus-ui" else 1, cases.index(c)),
    )
    items_by_name: dict[str, dict] = {}

    for case in ordered_cases:
        iters = case.smoke_iterations if smoke else case.iterations
        out_oxc = output / f"{case.case_name}.oxc"
        case_scratch = build_scratch / case.case_name

        if case.kind == "pui-app":
            tsx = _perceus_workload_tsx(case.workload, iters)
            smap, styles_bytes = _compile_perceus_ui_case(
                qjsc_bin, case_scratch, out_oxc, tsx, case.build_flags
            )
            style_maps_by_workload[(case.group, case.workload)] = smap
            image_sizes[case.case_name] = {
                "oxc_bytes": out_oxc.stat().st_size,
                "styles_bytes": styles_bytes,
                "shipped_bytes": out_oxc.stat().st_size + styles_bytes,
            }
        elif case.kind == "control":
            key = (case.group, case.workload)
            if key not in style_maps_by_workload:
                tsx = _perceus_workload_tsx(case.workload, iters)
                smap, _ = _compile_perceus_ui_case(
                    qjsc_bin, case_scratch / "_pui_styles", case_scratch / "_tmp.oxc", tsx
                )
                style_maps_by_workload[key] = smap
            min_js_bytes = _compile_control_case(
                qjsc_bin,
                case_scratch,
                out_oxc,
                control_js_cache[case.variant],
                style_maps_by_workload[key],
                case.workload,
                iters,
            )
            image_sizes[case.case_name] = {
                "minified_js_bytes": min_js_bytes,
                "oxc_bytes": out_oxc.stat().st_size,
                "shipped_bytes": out_oxc.stat().st_size,
            }
        elif case.kind.startswith("ablation-pui:"):
            base_wk = case.kind.split(":", 1)[1]
            tsx = _perceus_workload_tsx(base_wk, iters)
            _, styles_bytes = _compile_perceus_ui_case(
                qjsc_bin, case_scratch, out_oxc, tsx, case.build_flags
            )
            image_sizes[case.case_name] = {
                "oxc_bytes": out_oxc.stat().st_size,
                "styles_bytes": styles_bytes,
                "shipped_bytes": out_oxc.stat().st_size + styles_bytes,
            }
        elif case.kind == "ablation-ts":
            ts_src = _ablation_ts_source(case.variant, iters)
            _compile_ts_ablation_case(qjsc_bin, case_scratch, out_oxc, ts_src)
            image_sizes[case.case_name] = {
                "oxc_bytes": out_oxc.stat().st_size,
                "shipped_bytes": out_oxc.stat().st_size,
            }
        else:
            raise ValueError(f"unsupported UiCase kind: {case.kind}")

        shutil.rmtree(case_scratch, ignore_errors=True)

        probe = _run_qjs_flat_host(qjs_bin, out_oxc)
        if probe.returncode != 0:
            raise RuntimeError(
                f"FlatBufferUiHost verification failed on {case.case_name} (exit {probe.returncode}):\n"
                f"stdout={probe.stdout}\nstderr={probe.stderr}"
            )
        expected = probe.stdout
        checksum = _extract_checksum(expected)
        host_ops = _extract_ops(expected)
        checksums_by_workload.setdefault((case.group, case.workload), {})[case.variant] = checksum

        items_by_name[case.case_name] = {
            "case": case.case_name,
            "group": case.group,
            "workload": case.workload,
            "variant": case.variant,
            "size": iters,
            "path": str(out_oxc),
            "sha256": digest(out_oxc),
            "expected": expected,
            "checksum": checksum,
            "host_ops": host_ops,
        }

    shutil.rmtree(build_scratch, ignore_errors=True)

    for case in cases:
        manifest_items.append(items_by_name[case.case_name])

    # Cross-framework & ablation semantic equivalence check: every variant of a
    # workload MUST produce the exact same 64-bit FlatBufferUiHost scene checksum!
    for (grp, wk), variants in checksums_by_workload.items():
        distinct = set(variants.values())
        if len(distinct) != 1:
            raise ValueError(
                f"FlatBufferUiHost scene checksum mismatch across variants for {grp}/{wk}: {variants}"
            )

    manifest = {
        "schema": 2,
        "suite": "perceus-ui",
        "group": group,
        "smoke": smoke,
        "generator_sha256": digest(__file__),
        "controls": controls_meta,
        "image_sizes": image_sizes,
        "metadata": {
            "workloads": {
                "workloads": manifest_items,
            }
        },
    }
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return manifest


def _sample_instructions(sample: dict) -> float | None:
    hw = sample.get("hardware_counters", {})
    vals = hw.get("values") or {}
    if "instructions" in vals:
        return float(vals["instructions"])
    if "instructions_retired" in vals:
        return float(vals["instructions_retired"])
    return None


def _case_metrics(results: dict) -> dict[str, dict]:
    by_case: dict[str, list[dict]] = {}
    for sample in results.get("samples", []):
        if sample.get("status") == "ok":
            by_case.setdefault(sample["case"], []).append(sample)

    metrics = {}
    for case_name, group in by_case.items():
        walls = [s["process_wall_ns"] / 1e6 for s in group]
        instrs = [v for s in group if (v := _sample_instructions(s)) is not None]
        rss = [
            hw
            for s in group
            if (hw := (s.get("hardware_counters", {}).get("values") or {}).get("maximum_resident_set_size"))
        ]
        metrics[case_name] = {
            "samples": len(group),
            "median_wall_ms": statistics.median(walls),
            "min_wall_ms": min(walls),
            "max_wall_ms": max(walls),
            "median_instructions": statistics.median(instrs) if len(instrs) == len(group) and instrs else None,
            "median_rss_bytes": statistics.median(rss) if rss else None,
        }
    return metrics


def _geomean(values: list[float]) -> float | None:
    clean = [v for v in values if v and v > 0]
    if not clean:
        return None
    return math.exp(sum(math.log(v) for v in clean) / len(clean))


def _parse_memory_report(report_text: str) -> dict:
    gcs = 0
    max_pause_ms = 0.0
    freed_kib = 0.0
    live_kib = 0.0
    reserved_kib = 0.0

    m_gc_stats = re.search(
        r"gc:\s+(\d+)\s+collections,\s+total pause\s+[\d.]+\s+ms,.*?max\s+([\d.]+)\s+ms",
        report_text,
    )
    if m_gc_stats:
        gcs = int(m_gc_stats.group(1))
        max_pause_ms = float(m_gc_stats.group(2))

    m_gc_mem = re.search(
        r"gc:\s+(\d+)\s+collections,\s+\d+\s+records and\s+([\d.]+)\s+KiB freed,\s+live\s+([\d.]+)\s+KiB",
        report_text,
    )
    if m_gc_mem:
        gcs = max(gcs, int(m_gc_mem.group(1)))
        freed_kib = float(m_gc_mem.group(2))
        live_kib = float(m_gc_mem.group(3))

    m_res = re.search(r"heap reserved:\s+([\d.]+)\s+KiB", report_text)
    if m_res:
        reserved_kib = float(m_res.group(1))

    used_kib = 0.0
    for row_kind in (
        "objects", "packed", "shapes", "strings", "symbols",
        "bigints", "cells", "functions", "bytecode", "internals", "values",
    ):
        m_row = re.search(rf"^{row_kind}\s+\d+\s+\d+\s+([\d.]+)\s+KiB", report_text, re.MULTILINE)
        if m_row:
            used_kib += float(m_row.group(1))

    return {
        "gc_collections": gcs,
        "max_pause_ms": max_pause_ms,
        "freed_bytes": int(round(freed_kib * 1024)),
        "live_bytes": int(round((used_kib or live_kib) * 1024)),
        "reserved_bytes": int(round(reserved_kib * 1024)),
    }


def evaluate_and_format_table(
    results: dict,
    controls_meta: dict | None = None,
    image_sizes: dict[str, dict] | None = None,
    gc_report: dict[str, dict] | None = None,
    gate: str | None = None,
    max_update_ratio: float = 0.50,
    max_mount_ratio: float = 0.70,
    max_size_ratio: float = 0.50,
) -> tuple[str, bool]:
    workloads_meta = {w["case"]: w for w in results["metadata"]["workloads"]}
    metrics = _case_metrics(results)
    has_instr = any(m["median_instructions"] is not None for m in metrics.values())
    metric_label = "Retired instructions" if has_instr else "Wall time (ms)"

    lines: list[str] = [
        "# Perceus-UI benchmark report",
        "",
        f"- Deciding metric: {metric_label}",
        "- Host backend: native Rust `FlatBufferUiHost` (`core/src/ui_host.rs`)",
        "",
    ]

    if controls_meta:
        lines += [
            "## Control framework versions and rendering paths",
            "",
            "| Control | Package & fixed version | Compiler | Host connection |",
            "| --- | --- | --- | --- |",
        ]
        for ctrl in CONTROLS:
            if ctrl in controls_meta:
                cm = controls_meta[ctrl]
                lines.append(
                    f"| `{ctrl}` | `{cm['package']}@{cm['version']}` | `{cm['compiler']}` | {cm['renderingPath']} |"
                )
        lines.append("")

    def primary_val(case_name: str) -> float | None:
        m = metrics.get(case_name)
        if not m:
            return None
        return m["median_instructions"] if has_instr else m["median_wall_ms"]

    def fmt_primary(v: float | None) -> str:
        if v is None:
            return "n/a"
        return f"{int(round(v)):,}" if has_instr else f"{v:.2f} ms"

    # 1. Cross-framework comparison table (applications + operations + cold-start)
    shared_rows: dict[tuple[str, str], dict[str, str]] = {}
    for case_name, meta in workloads_meta.items():
        grp = meta.get("group", "")
        if grp in ("applications", "operations", "cold-start"):
            shared_rows.setdefault((grp, meta["workload"]), {})[meta["variant"]] = case_name

    update_ratios: list[float] = []
    mount_ratios: list[float] = []
    present_controls = [
        c for c in CONTROLS
        if any(c in variants for variants in shared_rows.values())
    ]

    if shared_rows and present_controls:
        hdr_ctrls = " | ".join(f"`{c}`" for c in present_controls)
        align_ctrls = " | ".join("---:" for _ in present_controls)
        lines += [
            "## Framework comparison (same `quickjs-oxide` build)",
            "",
            f"| Group | Workload | `perceus-ui` | {hdr_ctrls} | `perceus-ui` / best control |",
            f"| --- | --- | ---: | {align_ctrls} | ---: |",
        ]
        for (grp, wk), variants in sorted(shared_rows.items()):
            pui_val = primary_val(variants.get("perceus-ui", ""))
            ctrl_vals = {c: primary_val(variants.get(c, "")) for c in present_controls}
            valid_ctrls = [v for v in ctrl_vals.values() if v is not None and v > 0]
            best_ctrl = min(valid_ctrls) if valid_ctrls else None
            ratio = (pui_val / best_ctrl) if (pui_val is not None and best_ctrl) else None
            if ratio is not None:
                if wk in MOUNT_WORKLOADS:
                    mount_ratios.append(ratio)
                elif wk in UPDATE_WORKLOADS:
                    update_ratios.append(ratio)

            ctrl_cells = " | ".join(fmt_primary(ctrl_vals[c]) for c in present_controls)
            ratio_str = f"×{ratio:.3f}" if ratio is not None else "n/a"
            lines.append(
                f"| {grp} | `{wk}` | {fmt_primary(pui_val)} | {ctrl_cells} | **{ratio_str}** |"
            )

        gm_update = _geomean(update_ratios)
        gm_mount = _geomean(mount_ratios)
        lines.append("")
        if gm_update is not None:
            lines.append(f"- Geometric mean update ratio vs best control: **×{gm_update:.3f}**")
        if gm_mount is not None:
            lines.append(f"- Geometric mean mount / cold-start ratio vs best control: **×{gm_mount:.3f}**")
        lines.append("")

    # 2. Deciding experiments & ablations
    ablation_pairs = [
        ("perceus", "ui-exp-perceus-off", "ui-exp-perceus-on", "Perceus in-place reuse OFF vs ON (`hero`)"),
        ("dirty-bits", "ui-exp-dirty-off", "ui-exp-dirty-on", "Dirty bits OFF (everything dirty) vs ON (`stats`)"),
        ("host-encoding", "ui-exp-host-cmdbuf", "ui-exp-host-direct", "Command buffer vs direct non-retaining host calls"),
        ("scalar-write", "ui-exp-write-spread", "ui-exp-write-slot", "Spread with reuse check vs direct `PackedStruct` slot write"),
        ("dynamic-text", "ui-exp-text-retaining", "ui-exp-text-borrow", "Retaining host call vs `E3` non-retaining borrow call"),
    ]
    present_ablations = [
        row for row in ablation_pairs
        if row[1] in workloads_meta and row[2] in workloads_meta
    ]
    if present_ablations:
        lines += [
            "## Stage A deciding experiments and ablations",
            "",
            "| Experiment | Baseline A | Candidate B | B / A | A freed/GC | B freed/GC |",
            "| --- | ---: | ---: | ---: | ---: | ---: |",
        ]
        for label, case_a, case_b, desc in present_ablations:
            va = primary_val(case_a)
            vb = primary_val(case_b)
            ratio = (vb / va) if (va and vb) else None
            rs = f"×{ratio:.3f}" if ratio is not None else "n/a"
            ga = (gc_report or {}).get(case_a)
            gb = (gc_report or {}).get(case_b)
            ga_str = f"{ga.get('freed_bytes', 0):,} B / {ga.get('gc_collections', 0)} GC" if ga else "n/a"
            gb_str = f"{gb.get('freed_bytes', 0):,} B / {gb.get('gc_collections', 0)} GC" if gb else "n/a"
            lines.append(
                f"| `{label}` ({desc}) | {fmt_primary(va)} | {fmt_primary(vb)} | **{rs}** | {ga_str} | {gb_str} |"
            )
        lines.append("")

    # 3. Shipped image sizes (`hero` application: minified JS + `.oxc` image bytes)
    size_ratio = None
    if image_sizes:
        hero_cases = [f"ui-app-hero-{fw}" for fw in FRAMEWORKS if f"ui-app-hero-{fw}" in image_sizes]
        if hero_cases:
            lines += [
                "## Shipped image sizes (`hero` application)",
                "",
                "| Framework | Minified JS source | `.oxc` image | `styles.json` | Total shipped image |",
                "| --- | ---: | ---: | ---: | ---: |",
            ]
            ctrl_shipped: list[int] = []
            pui_shipped: int | None = None
            for fw in FRAMEWORKS:
                key = f"ui-app-hero-{fw}"
                if key not in image_sizes:
                    continue
                entry = image_sizes[key]
                raw_sz = entry if isinstance(entry, dict) else {"oxc_bytes": int(entry), "shipped_bytes": int(entry)}
                min_js = raw_sz.get("minified_js_bytes")
                oxc_b = raw_sz.get("oxc_bytes", 0)
                st_b = raw_sz.get("styles_bytes", 0)
                tot_b = raw_sz.get("shipped_bytes", oxc_b + st_b)
                if fw == "perceus-ui":
                    pui_shipped = tot_b
                else:
                    ctrl_shipped.append(tot_b)
                min_str = f"{min_js:,} B" if min_js is not None else "n/a (compiled `.tsx`)"
                st_str = f"{st_b:,} B" if st_b else "0 B"
                lines.append(f"| `{fw}` | {min_str} | {oxc_b:,} B | {st_str} | **{tot_b:,} B** |")
            if pui_shipped and ctrl_shipped:
                size_ratio = pui_shipped / min(ctrl_shipped)
                lines.append("")
                lines.append(f"- Shipped `.oxc` image ratio vs smallest control: **×{size_ratio:.3f}**")
            lines.append("")

    # 4. Steady-state memory & collector telemetry
    steady_gc_ok = True
    if gc_report:
        lines += [
            "## Steady-state memory and collector telemetry",
            "",
            "| Case | GC collections | Freed garbage | Live heap | Reserved heap | Max pause |",
            "| --- | ---: | ---: | ---: | ---: | ---: |",
        ]
        for case_name, rep in sorted(gc_report.items()):
            gcs = rep.get("gc_collections", 0)
            if (
                case_name.endswith("-perceus-ui")
                and any(case_name.startswith(f"ui-app-{a}-") for a in ("hero", "stats", "music"))
                and gcs > 0
            ):
                steady_gc_ok = False
            lines.append(
                f"| `{case_name}` | {gcs} | {rep.get('freed_bytes', 0):,} B "
                f"| {rep.get('live_bytes', 0):,} B | {rep.get('reserved_bytes', 0):,} B "
                f"| {rep.get('max_pause_ms', 0.0):.3f} ms |"
            )
        lines.append("")

    passed = True
    if gate == "release":
        gm_upd = _geomean(update_ratios)
        gm_mnt = _geomean(mount_ratios)
        upd_ok = gm_upd is not None and gm_upd <= max_update_ratio
        mnt_ok = gm_mnt is None or gm_mnt <= max_mount_ratio
        sz_ok = size_ratio is None or size_ratio <= max_size_ratio
        passed = upd_ok and mnt_ok and sz_ok and steady_gc_ok
        lines += [
            "## Release gates",
            "",
            f"- Update ratio gate (<= ×{max_update_ratio:.2f} best control): "
            + (f"×{gm_upd:.3f} ({'pass' if upd_ok else 'FAIL'})" if gm_upd is not None else "FAIL (no data)"),
            f"- Mount / cold-start ratio gate (<= ×{max_mount_ratio:.2f} best control): "
            + (f"×{gm_mnt:.3f} ({'pass' if mnt_ok else 'FAIL'})" if gm_mnt is not None else "skipped"),
            f"- Shipped `.oxc` image ratio gate (<= ×{max_size_ratio:.2f} smallest control): "
            + (f"×{size_ratio:.3f} ({'pass' if sz_ok else 'FAIL'})" if size_ratio is not None else "skipped"),
            f"- Steady-state periodic updates forced GC collections (== 0): {'pass' if steady_gc_ok else 'FAIL'}",
            "",
        ]

    return "\n".join(lines), passed


def _cmd_build(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ui build")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--group", choices=GROUPS, default="all")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--qjs", type=Path, default=None)
    parser.add_argument("--qjsc", type=Path, default=None)
    args = parser.parse_args(argv)
    manifest = build_workloads(
        args.output,
        group=args.group,
        smoke=args.smoke,
        qjs=args.qjs,
        qjsc=args.qjsc,
    )
    count = len(manifest["metadata"]["workloads"]["workloads"])
    print(f"Compiled {count} Perceus-UI & control `.oxc` benchmark workloads in {args.output}")
    return 0


def _cmd_table(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ui table")
    parser.add_argument("results", type=Path)
    parser.add_argument("--gate", choices=["release"], default=None)
    parser.add_argument("--max-update-ratio", type=float, default=0.50)
    parser.add_argument("--max-mount-ratio", type=float, default=0.70)
    parser.add_argument("--max-size-ratio", type=float, default=0.50)
    args = parser.parse_args(argv)
    payload = json.loads(args.results.read_text())
    text, passed = evaluate_and_format_table(
        payload,
        controls_meta=payload.get("controls"),
        image_sizes=payload.get("image_sizes"),
        gc_report=payload.get("gc_report"),
        gate=args.gate,
        max_update_ratio=args.max_update_ratio,
        max_mount_ratio=args.max_mount_ratio,
        max_size_ratio=args.max_size_ratio,
    )
    sys.stdout.write(text)
    return 0 if passed else 1


def _cmd_sweep(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ui sweep")
    parser.add_argument("--qjs", type=Path, required=True, help="release qjs binary built with --features ui")
    parser.add_argument("--qjsc", type=Path, default=None, help="release qjsc binary built with --features ui")
    parser.add_argument("--output", type=Path, required=True, help="new output directory")
    parser.add_argument("--group", choices=GROUPS, default="all")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--cpu", type=int, default=None)
    parser.add_argument("--no-counters", action="store_true")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--gate", choices=["release"], default=None)
    args = parser.parse_args(argv)

    qjs, qjsc = _find_ui_binaries(qjs=args.qjs, qjsc=args.qjsc)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)

    workloads_dir = output / "workloads"
    manifest = build_workloads(
        workloads_dir,
        group=args.group,
        smoke=args.smoke,
        qjs=qjs,
        qjsc=qjsc,
    )

    run_args = [
        "--manifest", str(workloads_dir / "manifest.json"),
        "--engine", f"oxide={qjs}",
        "--repeat", str(args.repeat),
        "--output", str(output / "run"),
    ]
    if not args.no_counters:
        if platform.system() == "Linux":
            if args.cpu is not None:
                run_args += ["--cpu", str(args.cpu)]
            run_args.append("--linux-counters")
        elif platform.system() == "Darwin" and os.access("/usr/bin/time", os.X_OK):
            run_args.append("--darwin-counters")

    prev_env = os.environ.get("OXIDE_UI_FLAT_HOST")
    os.environ["OXIDE_UI_FLAT_HOST"] = "1"
    try:
        with contextlib.redirect_stdout(io.StringIO()):
            run_status = runner.main(run_args)
    finally:
        if prev_env is None:
            os.environ.pop("OXIDE_UI_FLAT_HOST", None)
        else:
            os.environ["OXIDE_UI_FLAT_HOST"] = prev_env

    results = json.loads((output / "run" / "results.json").read_text())

    # Collector & heap report on application and ablation workloads
    gc_report: dict[str, dict] = {}
    for item in results["metadata"]["workloads"]:
        if item.get("group") in ("applications", "ablations"):
            res = _run_qjs_flat_host(
                qjs,
                Path(item["path"]),
                extra_args=["--gc-stats", "--memory-report"],
            )
            if res.returncode == 0:
                gc_report[item["case"]] = _parse_memory_report(res.stderr + "\n" + res.stdout)

    results["controls"] = manifest.get("controls")
    results["image_sizes"] = manifest.get("image_sizes")
    results["gc_report"] = gc_report
    results["qjs_binary"] = binary_metadata(qjs)
    results["qjsc_binary"] = binary_metadata(qjsc)
    results["host_machine"] = machine_metadata()
    (output / "results.json").write_text(json.dumps(results, indent=2) + "\n")

    summary_md, gate_ok = evaluate_and_format_table(
        results,
        controls_meta=manifest.get("controls"),
        image_sizes=manifest.get("image_sizes"),
        gc_report=gc_report or None,
        gate=args.gate,
    )
    (output / "summary.md").write_text(summary_md)
    sys.stdout.write(summary_md)
    return 0 if (run_status == 0 and gate_ok) else 1


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv or argv[0] in ("-h", "--help"):
        print(__doc__.strip())
        return 0
    sub, rest = argv[0], argv[1:]
    if sub == "build":
        return _cmd_build(rest)
    if sub == "table":
        return _cmd_table(rest)
    if sub == "sweep":
        return _cmd_sweep(rest)
    print(f"bench.py ui: unknown subcommand: {sub}\n\n{__doc__.strip()}", file=sys.stderr)
    return 2
