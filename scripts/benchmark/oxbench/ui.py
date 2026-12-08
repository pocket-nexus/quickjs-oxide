"""Perceus-UI framework comparison, operations, and Stage A ablation benchmarks.

Subcommands:
  bench.py ui build --output DIR [--group GROUP] [--smoke] [--oracle node]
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

FRAMEWORKS = ("perceus-ui", "signals", "vapor", "vdom")
GROUPS = ("applications", "operations", "ablations", "all")

MOUNT_WORKLOADS = frozenset({"create-100", "create-1000"})
UPDATE_WORKLOADS = frozenset({
    "hero", "stats", "music",
    "update-10th", "select-row", "swap-rows", "remove-row", "append-100", "clear-rows",
})


@dataclass(frozen=True)
class UiCase:
    case_name: str
    group: str
    workload: str
    variant: str
    is_typescript: bool
    iterations: int
    smoke_iterations: int
    source_fn: object


# Shared deterministic flat-buffer scene host installed as `globalThis.ui` inside
# standalone JS/TS workloads so all frameworks execute against the exact same
# retained integer-handle operations and produce an identical 64-bit FNV-1a
# scene checksum (as two 32-bit hex words using Math.imul for 53-bit safety).
SHARED_UI_HARNESS_TS = """\
function __makeUiHost() {
  let nextId = 2;
  let opCount = 0;
  const maxNodes = 8192;
  const alive = new Uint8Array(maxNodes);
  const kind = new Uint8Array(maxNodes);
  const firstChild = new Int32Array(maxNodes);
  const nextSib = new Int32Array(maxNodes);
  const prevSib = new Int32Array(maxNodes);
  const parentOf = new Int32Array(maxNodes);
  const styleOf = new Int32Array(maxNodes);
  const prop0 = new Float64Array(maxNodes);
  const prop1 = new Float64Array(maxNodes);
  const textOf: string[] = new Array(maxNodes).fill("");
  const freeIds = new Int32Array(maxNodes);
  let freeTop = 0;

  styleOf.fill(-1);
  alive[1] = 1;
  kind[1] = 0;

  function allocId(): number {
    if (freeTop > 0) {
      freeTop -= 1;
      return freeIds[freeTop];
    }
    const id = nextId;
    nextId += 1;
    return id;
  }

  function detach(child: number): void {
    const p = parentOf[child];
    if (p === 0) return;
    const prev = prevSib[child];
    const next = nextSib[child];
    if (prev !== 0) nextSib[prev] = next;
    else firstChild[p] = next;
    if (next !== 0) prevSib[next] = prev;
    parentOf[child] = 0;
    prevSib[child] = 0;
    nextSib[child] = 0;
  }

  function destroySubtree(id: number): void {
    if (id <= 1 || alive[id] === 0) return;
    let c = firstChild[id];
    while (c !== 0) {
      const nxt = nextSib[c];
      parentOf[c] = 0;
      prevSib[c] = 0;
      nextSib[c] = 0;
      destroySubtree(c);
      c = nxt;
    }
    firstChild[id] = 0;
    alive[id] = 0;
    styleOf[id] = -1;
    prop0[id] = 0;
    prop1[id] = 0;
    textOf[id] = "";
    freeIds[freeTop] = id;
    freeTop += 1;
  }

  function createNode(t: number): number {
    opCount += 1;
    const id = allocId();
    alive[id] = 1;
    kind[id] = t & 3;
    styleOf[id] = -1;
    prop0[id] = 0;
    prop1[id] = 0;
    textOf[id] = "";
    return id;
  }

  function destroyNode(id: number): void {
    opCount += 1;
    detach(id);
    destroySubtree(id);
  }

  function insertBefore(parent: number, child: number, anchor: number): void {
    opCount += 1;
    if (parentOf[child] !== 0) detach(child);
    parentOf[child] = parent;
    if (anchor === 0) {
      let tail = firstChild[parent];
      if (tail === 0) {
        firstChild[parent] = child;
      } else {
        while (nextSib[tail] !== 0) tail = nextSib[tail];
        nextSib[tail] = child;
        prevSib[child] = tail;
      }
    } else {
      const prev = prevSib[anchor];
      prevSib[child] = prev;
      nextSib[child] = anchor;
      prevSib[anchor] = child;
      if (prev !== 0) nextSib[prev] = child;
      else firstChild[parent] = child;
    }
  }

  function removeChild(_parent: number, child: number): void {
    opCount += 1;
    detach(child);
  }

  function setStyle(id: number, s: number): void {
    opCount += 1;
    styleOf[id] = s | 0;
  }

  function setProp(id: number, propId: number, val: number): void {
    opCount += 1;
    if ((propId & 1) === 0) prop0[id] = val;
    else prop1[id] = val;
  }

  function setText(id: number, txt: string): void {
    opCount += 1;
    textOf[id] = txt;
  }

  function flushCommands(buf: Int32Array, wordLen: number): void {
    opCount += 1;
    let i = 0;
    while (i < wordLen) {
      const op = buf[i];
      if (op === 1) {
        const id = buf[i + 1];
        styleOf[id] = buf[i + 2];
        i += 3;
      } else if (op === 2) {
        const id = buf[i + 1];
        const pid = buf[i + 2];
        const v = buf[i + 3];
        if ((pid & 1) === 0) prop0[id] = v;
        else prop1[id] = v;
        i += 4;
      } else if (op === 3) {
        insertBefore(buf[i + 1], buf[i + 2], buf[i + 3]);
        opCount -= 1;
        i += 4;
      } else if (op === 4) {
        detach(buf[i + 1]);
        destroySubtree(buf[i + 1]);
        i += 2;
      } else {
        break;
      }
    }
  }

  function checksumHex(): string {
    let h1 = 0x811c9dc5 | 0;
    let h2 = 0x01000193 | 0;
    function mix(v: number): void {
      h1 = Math.imul(h1 ^ (v | 0), 0x01000193);
      h2 = Math.imul(h2 ^ ((v * 2654435761) | 0), 0x85ebca6b);
    }
    function walk(id: number, depth: number): void {
      mix(depth);
      mix(kind[id]);
      mix(styleOf[id]);
      mix((prop0[id] * 100) | 0);
      mix((prop1[id] * 100) | 0);
      const t = textOf[id];
      mix(t.length);
      for (let i = 0; i < t.length; i++) mix(t.charCodeAt(i));
      let c = firstChild[id];
      while (c !== 0) {
        walk(c, depth + 1);
        c = nextSib[c];
      }
    }
    walk(1, 0);
    const u1 = (h1 >>> 0).toString(16).padStart(8, "0");
    const u2 = (h2 >>> 0).toString(16).padStart(8, "0");
    return "0x" + u1 + u2;
  }

  function reset(): void {
    let c = firstChild[1];
    while (c !== 0) {
      const nxt = nextSib[c];
      parentOf[c] = 0;
      prevSib[c] = 0;
      nextSib[c] = 0;
      destroySubtree(c);
      c = nxt;
    }
    firstChild[1] = 0;
    nextId = 2;
    freeTop = 0;
    opCount = 0;
  }

  return {
    createNode,
    destroyNode,
    insertBefore,
    removeChild,
    setStyle,
    setProp,
    setText,
    replaceText: setText,
    flushCommands,
    checksumHex,
    reset,
    ops: () => opCount,
  };
}
"""


def _strip_ts_types_for_js(code: str) -> str:
    code = code.replace("const textOf: string[] =", "const textOf =")
    code = re.sub(
        r"\(([a-zA-Z0-9_,\s:]*)\):\s*[a-zA-Z0-9_\[\]|]+",
        lambda m: "(" + re.sub(r":\s*[a-zA-Z0-9_\[\]|]+", "", m.group(1)) + ")",
        code,
    )
    return code


SHARED_UI_HARNESS_JS = _strip_ts_types_for_js(SHARED_UI_HARNESS_TS)


def _emit_print_shim() -> str:
    return (
        'const __out = typeof print === "function" ? print : (s) => console.log(s);\n'
    )


# ---------------------------------------------------------------------------
# Applications group: hero, stats, music (identical scene output across all 4!)
# ---------------------------------------------------------------------------

def _app_workload_source(app_kind: str, framework: str, frames: int) -> str:
    is_ts = framework == "perceus-ui"
    harness = SHARED_UI_HARNESS_TS if is_ts else SHARED_UI_HARNESS_JS
    out_lines = [_emit_print_shim(), harness, "const ui = __makeUiHost();\n"]

    if app_kind == "hero":
        num_cards = 6
    elif app_kind == "stats":
        num_cards = 16
    else:  # music
        num_cards = 10

    if framework == "perceus-ui":
        out_lines.append(f"""\
interface CardItem {{
  id: number;
  value: number;
  active: boolean;
}}
interface AppModel {{
  tick: number;
  primary: number;
  accentStyle: number;
  cards: CardItem[];
}}
function initModel(): AppModel {{
  const cards: CardItem[] = [];
  for (let i = 0; i < {num_cards}; i++) {{
    cards.push({{ id: i, value: i * 10, active: (i & 1) === 0 }});
  }}
  return {{ tick: 0, primary: 100, accentStyle: 10, cards }};
}}
function txStepCard(c: CardItem, delta: number, flip: boolean): CardItem {{
  return {{ ...c, value: c.value + delta, active: flip ? !c.active : c.active }};
}}
function txFrame(m: AppModel, f: number): AppModel {{
  const idx = f % {num_cards};
  const nextPrimary = m.primary + ((f & 3) - 1);
  const nextAccent = (f & 7) === 0 ? 11 : 10;
  return {{
    ...m,
    tick: f,
    primary: nextPrimary,
    accentStyle: nextAccent,
    cards: m.cards.with(idx, txStepCard(m.cards[idx], 3, (f & 1) === 0)),
  }};
}}
const NODES = new Int32Array({2 + num_cards * 2});
const NUMS = new Float64Array({2 + num_cards * 2});
NUMS.fill(NaN);

function mountApp(m: AppModel): void {{
  const root = ui.createNode(0);
  ui.setStyle(root, m.accentStyle);
  ui.insertBefore(1, root, 0);
  const header = ui.createNode(1);
  ui.setStyle(header, 1);
  ui.setText(header, "H:" + m.primary);
  ui.insertBefore(root, header, 0);
  NODES[0] = root;
  NODES[1] = header;
  NUMS[0] = m.accentStyle;
  NUMS[1] = m.primary;
  for (let i = 0; i < {num_cards}; i++) {{
    const card = m.cards[i];
    const box = ui.createNode(0);
    const st = card.active ? 21 : 20;
    ui.setStyle(box, st);
    ui.setProp(box, 0, card.value);
    ui.insertBefore(root, box, 0);
    const lbl = ui.createNode(1);
    ui.setStyle(lbl, 2);
    ui.setText(lbl, "C" + card.id + "=" + card.value);
    ui.insertBefore(box, lbl, 0);
    NODES[2 + i * 2] = box;
    NODES[3 + i * 2] = lbl;
    NUMS[2 + i * 2] = st;
    NUMS[3 + i * 2] = card.value;
  }}
}}

function patchApp(m: AppModel, dirtyMask: number, dirtyRow: number): void {{
  if ((dirtyMask & 1) !== 0) {{
    if (NUMS[0] !== m.accentStyle) {{
      NUMS[0] = m.accentStyle;
      ui.setStyle(NODES[0], m.accentStyle);
    }}
    if (NUMS[1] !== m.primary) {{
      NUMS[1] = m.primary;
      ui.setText(NODES[1], "H:" + m.primary);
    }}
  }}
  if ((dirtyMask & 2) !== 0 && dirtyRow >= 0) {{
    const card = m.cards[dirtyRow];
    const st = card.active ? 21 : 20;
    const sSlot = 2 + dirtyRow * 2;
    const vSlot = 3 + dirtyRow * 2;
    if (NUMS[sSlot] !== st) {{
      NUMS[sSlot] = st;
      ui.setStyle(NODES[sSlot], st);
    }}
    if (NUMS[vSlot] !== card.value) {{
      NUMS[vSlot] = card.value;
      ui.setProp(NODES[sSlot], 0, card.value);
      ui.setText(NODES[vSlot], "C" + card.id + "=" + card.value);
    }}
  }}
}}

let model = initModel();
mountApp(model);
for (let f = 1; f <= {frames}; f++) {{
  const dirtyRow = f % {num_cards};
  model = txFrame(model, f);
  patchApp(model, 3, dirtyRow);
}}
__out("ui-bench app-{app_kind} perceus-ui: checksum=" + ui.checksumHex());
""")
    elif framework == "signals":
        out_lines.append(f"""\
let currentObserver = null;
function createSignal(initial) {{
  const s = {{
    value: initial,
    subs: new Set(),
    read() {{
      if (currentObserver !== null) s.subs.add(currentObserver);
      return s.value;
    }},
    write(next) {{
      if (s.value !== next) {{
        s.value = next;
        const snapshot = Array.from(s.subs);
        for (let i = 0; i < snapshot.length; i++) snapshot[i].run();
      }}
    }}
  }};
  return s;
}}
function createEffect(fn) {{
  const eff = {{
    fn,
    run() {{
      const prev = currentObserver;
      currentObserver = eff;
      eff.fn();
      currentObserver = prev;
    }}
  }};
  eff.run();
  return eff;
}}

const primarySig = createSignal(100);
const accentSig = createSignal(10);
const cards = [];
for (let i = 0; i < {num_cards}; i++) {{
  cards.push({{
    id: i,
    value: createSignal(i * 10),
    active: createSignal((i & 1) === 0),
  }});
}}

const root = ui.createNode(0);
createEffect(() => ui.setStyle(root, accentSig.read()));
ui.insertBefore(1, root, 0);
const header = ui.createNode(1);
ui.setStyle(header, 1);
createEffect(() => ui.setText(header, "H:" + primarySig.read()));
ui.insertBefore(root, header, 0);

for (let i = 0; i < {num_cards}; i++) {{
  const c = cards[i];
  const box = ui.createNode(0);
  createEffect(() => ui.setStyle(box, c.active.read() ? 21 : 20));
  createEffect(() => ui.setProp(box, 0, c.value.read()));
  ui.insertBefore(root, box, 0);
  const lbl = ui.createNode(1);
  ui.setStyle(lbl, 2);
  createEffect(() => ui.setText(lbl, "C" + c.id + "=" + c.value.read()));
  ui.insertBefore(box, lbl, 0);
}}

for (let f = 1; f <= {frames}; f++) {{
  const idx = f % {num_cards};
  primarySig.write(primarySig.value + ((f & 3) - 1));
  accentSig.write((f & 7) === 0 ? 11 : 10);
  const c = cards[idx];
  c.value.write(c.value.value + 3);
  if ((f & 1) === 0) c.active.write(!c.active.value);
}}
__out("ui-bench app-{app_kind} signals: checksum=" + ui.checksumHex());
""")
    elif framework == "vapor":
        out_lines.append(f"""\
let activeEffect = null;
const targetMap = new WeakMap();
function track(target, key) {{
  if (!activeEffect) return;
  let depsMap = targetMap.get(target);
  if (!depsMap) {{ depsMap = new Map(); targetMap.set(target, depsMap); }}
  let dep = depsMap.get(key);
  if (!dep) {{ dep = new Set(); depsMap.set(key, dep); }}
  dep.add(activeEffect);
}}
function trigger(target, key) {{
  const depsMap = targetMap.get(target);
  if (!depsMap) return;
  const dep = depsMap.get(key);
  if (!dep) return;
  const effects = Array.from(dep);
  for (let i = 0; i < effects.length; i++) effects[i]();
}}
function reactive(obj) {{
  return new Proxy(obj, {{
    get(t, k) {{ track(t, k); return t[k]; }},
    set(t, k, v) {{
      if (t[k] !== v) {{ t[k] = v; trigger(t, k); }}
      return true;
    }}
  }});
}}
function renderEffect(fn) {{
  const run = () => {{
    const prev = activeEffect;
    activeEffect = run;
    fn();
    activeEffect = prev;
  }};
  run();
}}

const state = reactive({{
  primary: 100,
  accentStyle: 10,
  cards: Array.from({{ length: {num_cards} }}, (_, i) =>
    reactive({{ id: i, value: i * 10, active: (i & 1) === 0 }})
  ),
}});

const root = ui.createNode(0);
renderEffect(() => ui.setStyle(root, state.accentStyle));
ui.insertBefore(1, root, 0);
const header = ui.createNode(1);
ui.setStyle(header, 1);
renderEffect(() => ui.setText(header, "H:" + state.primary));
ui.insertBefore(root, header, 0);

for (let i = 0; i < {num_cards}; i++) {{
  const card = state.cards[i];
  const box = ui.createNode(0);
  renderEffect(() => {{
    const st = card.active ? 21 : 20;
    ui.setStyle(box, st);
  }});
  renderEffect(() => {{
    ui.setProp(box, 0, card.value);
  }});
  ui.insertBefore(root, box, 0);
  const lbl = ui.createNode(1);
  ui.setStyle(lbl, 2);
  renderEffect(() => {{
    ui.setText(lbl, "C" + card.id + "=" + card.value);
  }});
  ui.insertBefore(box, lbl, 0);
}}

for (let f = 1; f <= {frames}; f++) {{
  const idx = f % {num_cards};
  state.primary = state.primary + ((f & 3) - 1);
  state.accentStyle = (f & 7) === 0 ? 11 : 10;
  const c = state.cards[idx];
  c.value = c.value + 3;
  if ((f & 1) === 0) c.active = !c.active;
}}
__out("ui-bench app-{app_kind} vapor: checksum=" + ui.checksumHex());
""")
    else:  # vdom (React/Preact-style virtual node tree & reconciler)
        out_lines.append(f"""\
function h(type, props, children) {{
  return {{ type, key: props.key, props, children, dom: 0, parent: null }};
}}
function mountVNode(vnode, parentDom) {{
  const dom = ui.createNode(vnode.type);
  vnode.dom = dom;
  if (vnode.props.style !== undefined) ui.setStyle(dom, vnode.props.style);
  if (vnode.props.prop0 !== undefined) ui.setProp(dom, 0, vnode.props.prop0);
  if (vnode.props.text !== undefined) ui.setText(dom, vnode.props.text);
  ui.insertBefore(parentDom, dom, 0);
  for (let i = 0; i < vnode.children.length; i++) {{
    vnode.children[i].parent = vnode;
    mountVNode(vnode.children[i], dom);
  }}
}}
function patchVNode(oldV, newV) {{
  const dom = oldV.dom;
  newV.dom = dom;
  for (const k in newV.props) {{
    if (k === "key") continue;
    const nv = newV.props[k];
    if (oldV.props[k] !== nv) {{
      if (k === "style") ui.setStyle(dom, nv);
      else if (k === "prop0") ui.setProp(dom, 0, nv);
      else if (k === "text") ui.setText(dom, nv);
    }}
  }}
  for (let i = 0; i < newV.children.length; i++) {{
    newV.children[i].parent = newV;
    patchVNode(oldV.children[i], newV.children[i]);
  }}
}}

let state = {{
  primary: 100,
  accentStyle: 10,
  cards: Array.from({{ length: {num_cards} }}, (_, i) => ({{
    id: i, value: i * 10, active: (i & 1) === 0
  }})),
}};

function renderTree(s) {{
  const children = [
    h(1, {{ key: "hdr", style: 1, text: "H:" + s.primary }}, []),
  ];
  for (let i = 0; i < s.cards.length; i++) {{
    const c = s.cards[i];
    children.push(
      h(0, {{ key: c.id, style: c.active ? 21 : 20, prop0: c.value }}, [
        h(1, {{ key: "t", style: 2, text: "C" + c.id + "=" + c.value }}, []),
      ])
    );
  }}
  return h(0, {{ key: "root", style: s.accentStyle }}, children);
}}

let prevTree = renderTree(state);
mountVNode(prevTree, 1);
for (let f = 1; f <= {frames}; f++) {{
  const idx = f % {num_cards};
  const nextCards = state.cards.slice();
  const old = nextCards[idx];
  nextCards[idx] = {{
    id: old.id,
    value: old.value + 3,
    active: (f & 1) === 0 ? !old.active : old.active,
  }};
  state = {{
    primary: state.primary + ((f & 3) - 1),
    accentStyle: (f & 7) === 0 ? 11 : 10,
    cards: nextCards,
  }};
  const nextTree = renderTree(state);
  patchVNode(prevTree, nextTree);
  prevTree = nextTree;
}}
__out("ui-bench app-{app_kind} vdom: checksum=" + ui.checksumHex());
""")
    return "".join(out_lines)


# ---------------------------------------------------------------------------
# Operations group: create-100, create-1000, update-10th, select-row,
#                   swap-rows, remove-row, append-100, clear-rows
# ---------------------------------------------------------------------------

def _op_workload_source(op_kind: str, framework: str, rounds: int) -> str:
    is_ts = framework == "perceus-ui"
    harness = SHARED_UI_HARNESS_TS if is_ts else SHARED_UI_HARNESS_JS
    base_rows = 1000 if op_kind == "create-1000" else 100

    header = "".join([_emit_print_shim(), harness, "const ui = __makeUiHost();\n"])

    if framework == "perceus-ui":
        return header + f"""\
interface Row {{
  id: number;
  score: number;
  selected: boolean;
}}
const rowNodes = new Int32Array(2048);
const txtNodes = new Int32Array(2048);
const cachedStyle = new Int32Array(2048);
const cachedScore = new Int32Array(2048);

function mountList(container: number, rows: Row[]): void {{
  for (let i = 0; i < rows.length; i++) {{
    const r = rows[i];
    const box = ui.createNode(0);
    const st = r.selected ? 31 : 30;
    ui.setStyle(box, st);
    ui.setProp(box, 0, r.score);
    ui.insertBefore(container, box, 0);
    const tx = ui.createNode(1);
    ui.setStyle(tx, 3);
    ui.setText(tx, "R" + r.id + ":" + r.score);
    ui.insertBefore(box, tx, 0);
    rowNodes[i] = box;
    txtNodes[i] = tx;
    cachedStyle[i] = st;
    cachedScore[i] = r.score;
  }}
}}

function patchRow(i: number, r: Row): void {{
  const st = r.selected ? 31 : 30;
  if (cachedStyle[i] !== st) {{
    cachedStyle[i] = st;
    ui.setStyle(rowNodes[i], st);
  }}
  if (cachedScore[i] !== r.score) {{
    cachedScore[i] = r.score;
    ui.setProp(rowNodes[i], 0, r.score);
    ui.setText(txtNodes[i], "R" + r.id + ":" + r.score);
  }}
}}

function bumpRow(r: Row, add: number): Row {{
  return {{ ...r, score: r.score + add }};
}}
function setSel(r: Row, sel: boolean): Row {{
  return {{ ...r, selected: sel }};
}}

function makeRows(n: number): Row[] {{
  const arr: Row[] = [];
  for (let i = 0; i < n; i++) arr.push({{ id: i, score: i * 5, selected: false }});
  return arr;
}}

let container = ui.createNode(0);
ui.setStyle(container, 5);
ui.insertBefore(1, container, 0);
let rows = makeRows({base_rows});
if ("{op_kind}" !== "create-100" && "{op_kind}" !== "create-1000") {{
  mountList(container, rows);
}}

for (let step = 0; step < {rounds}; step++) {{
  if ("{op_kind}" === "create-100" || "{op_kind}" === "create-1000") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows({base_rows});
    mountList(container, rows);
  }} else if ("{op_kind}" === "update-10th") {{
    for (let i = 0; i < rows.length; i += 10) {{
      rows = rows.with(i, bumpRow(rows[i], 7));
      patchRow(i, rows[i]);
    }}
  }} else if ("{op_kind}" === "select-row") {{
    const prev = step === 0 ? -1 : ((step - 1) * 7) % rows.length;
    const cur = (step * 7) % rows.length;
    if (prev >= 0 && prev !== cur) {{
      rows = rows.with(prev, setSel(rows[prev], false));
      patchRow(prev, rows[prev]);
    }}
    rows = rows.with(cur, setSel(rows[cur], true));
    patchRow(cur, rows[cur]);
  }} else if ("{op_kind}" === "swap-rows") {{
    const a = (step * 3) % 90 + 2;
    const b = rows.length - 2 - (step % 10);
    if (a !== b) {{
      const ra = rows[a];
      const rb = rows[b];
      rows = rows.with(a, rb).with(b, ra);
      const anchorA = a + 1 < rows.length ? rowNodes[a + 1] : 0;
      const anchorB = b + 1 < rows.length ? rowNodes[b + 1] : 0;
      const domA = rowNodes[a];
      const domB = rowNodes[b];
      const txtA = txtNodes[a];
      const txtB = txtNodes[b];
      const stA = cachedStyle[a];
      const stB = cachedStyle[b];
      const scA = cachedScore[a];
      const scB = cachedScore[b];
      ui.insertBefore(container, domB, anchorA === domB ? domA : anchorA);
      ui.insertBefore(container, domA, anchorB);
      rowNodes[a] = domB; rowNodes[b] = domA;
      txtNodes[a] = txtB; txtNodes[b] = txtA;
      cachedStyle[a] = stB; cachedStyle[b] = stA;
      cachedScore[a] = scB; cachedScore[b] = scA;
    }}
  }} else if ("{op_kind}" === "remove-row") {{
    if (rows.length <= 20) {{
      ui.reset();
      container = ui.createNode(0);
      ui.setStyle(container, 5);
      ui.insertBefore(1, container, 0);
      rows = makeRows({base_rows});
      mountList(container, rows);
    }}
    const idx = step % rows.length;
    ui.destroyNode(rowNodes[idx]);
    const next: Row[] = [];
    for (let i = 0; i < rows.length; i++) if (i !== idx) next.push(rows[i]);
    for (let i = idx; i < next.length; i++) {{
      rowNodes[i] = rowNodes[i + 1];
      txtNodes[i] = txtNodes[i + 1];
      cachedStyle[i] = cachedStyle[i + 1];
      cachedScore[i] = cachedScore[i + 1];
    }}
    rows = next;
  }} else if ("{op_kind}" === "append-100") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows(100);
    mountList(container, rows);
    for (let k = 0; k < 100; k++) {{
      const id = 100 + k;
      const r: Row = {{ id, score: id * 5, selected: false }};
      rows.push(r);
      const box = ui.createNode(0);
      ui.setStyle(box, 30);
      ui.setProp(box, 0, r.score);
      ui.insertBefore(container, box, 0);
      const tx = ui.createNode(1);
      ui.setStyle(tx, 3);
      ui.setText(tx, "R" + r.id + ":" + r.score);
      ui.insertBefore(box, tx, 0);
      rowNodes[id] = box;
      txtNodes[id] = tx;
      cachedStyle[id] = 30;
      cachedScore[id] = r.score;
    }}
  }} else if ("{op_kind}" === "clear-rows") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows(100);
    mountList(container, rows);
    for (let i = 0; i < rows.length; i++) ui.destroyNode(rowNodes[i]);
    rows = [];
  }}
}}
__out("ui-bench op-{op_kind} perceus-ui: checksum=" + ui.checksumHex());
"""

    if framework in ("signals", "vapor"):
        use_proxy = "true" if framework == "vapor" else "false"
        return header + f"""\
let currentObs = null;
function makeRowState(id, score, selected) {{
  if ({use_proxy}) {{
    const deps = {{ score: new Set(), selected: new Set() }};
    return new Proxy({{ id, score, selected }}, {{
      get(t, k) {{
        if (currentObs && deps[k]) deps[k].add(currentObs);
        return t[k];
      }},
      set(t, k, v) {{
        if (t[k] !== v) {{
          t[k] = v;
          if (deps[k]) {{
            const list = Array.from(deps[k]);
            for (let i = 0; i < list.length; i++) list[i]();
          }}
        }}
        return true;
      }}
    }});
  }} else {{
    const sSubs = new Set();
    const selSubs = new Set();
    return {{
      id,
      get score() {{ if (currentObs) sSubs.add(currentObs); return score; }},
      set score(v) {{
        if (score !== v) {{
          score = v;
          const list = Array.from(sSubs);
          for (let i = 0; i < list.length; i++) list[i]();
        }}
      }},
      get selected() {{ if (currentObs) selSubs.add(currentObs); return selected; }},
      set selected(v) {{
        if (selected !== v) {{
          selected = v;
          const list = Array.from(selSubs);
          for (let i = 0; i < list.length; i++) list[i]();
        }}
      }}
    }};
  }}
}}
function effect(fn) {{
  const run = () => {{
    const prev = currentObs;
    currentObs = run;
    fn();
    currentObs = prev;
  }};
  run();
}}
function mountRow(container, r) {{
  const box = ui.createNode(0);
  effect(() => ui.setStyle(box, r.selected ? 31 : 30));
  effect(() => ui.setProp(box, 0, r.score));
  ui.insertBefore(container, box, 0);
  const tx = ui.createNode(1);
  ui.setStyle(tx, 3);
  effect(() => ui.setText(tx, "R" + r.id + ":" + r.score));
  ui.insertBefore(box, tx, 0);
  return box;
}}
function makeRows(n) {{
  const arr = [];
  for (let i = 0; i < n; i++) arr.push(makeRowState(i, i * 5, false));
  return arr;
}}

let container = ui.createNode(0);
ui.setStyle(container, 5);
ui.insertBefore(1, container, 0);
let rows = makeRows({base_rows});
let doms = [];
if ("{op_kind}" !== "create-100" && "{op_kind}" !== "create-1000") {{
  for (let i = 0; i < rows.length; i++) doms.push(mountRow(container, rows[i]));
}}

for (let step = 0; step < {rounds}; step++) {{
  if ("{op_kind}" === "create-100" || "{op_kind}" === "create-1000") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows({base_rows});
    doms = [];
    for (let i = 0; i < rows.length; i++) doms.push(mountRow(container, rows[i]));
  }} else if ("{op_kind}" === "update-10th") {{
    for (let i = 0; i < rows.length; i += 10) rows[i].score = rows[i].score + 7;
  }} else if ("{op_kind}" === "select-row") {{
    const prev = step === 0 ? -1 : ((step - 1) * 7) % rows.length;
    const cur = (step * 7) % rows.length;
    if (prev >= 0 && prev !== cur) rows[prev].selected = false;
    rows[cur].selected = true;
  }} else if ("{op_kind}" === "swap-rows") {{
    const a = (step * 3) % 90 + 2;
    const b = rows.length - 2 - (step % 10);
    if (a !== b) {{
      const tmpR = rows[a]; rows[a] = rows[b]; rows[b] = tmpR;
      const anchorA = a + 1 < doms.length ? doms[a + 1] : 0;
      const anchorB = b + 1 < doms.length ? doms[b + 1] : 0;
      const domA = doms[a]; const domB = doms[b];
      ui.insertBefore(container, domB, anchorA === domB ? domA : anchorA);
      ui.insertBefore(container, domA, anchorB);
      doms[a] = domB; doms[b] = domA;
    }}
  }} else if ("{op_kind}" === "remove-row") {{
    if (rows.length <= 20) {{
      ui.reset();
      container = ui.createNode(0);
      ui.setStyle(container, 5);
      ui.insertBefore(1, container, 0);
      rows = makeRows({base_rows});
      doms = [];
      for (let i = 0; i < rows.length; i++) doms.push(mountRow(container, rows[i]));
    }}
    const idx = step % rows.length;
    ui.destroyNode(doms[idx]);
    rows.splice(idx, 1);
    doms.splice(idx, 1);
  }} else if ("{op_kind}" === "append-100") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows(100);
    doms = [];
    for (let i = 0; i < rows.length; i++) doms.push(mountRow(container, rows[i]));
    for (let k = 0; k < 100; k++) {{
      const id = 100 + k;
      const r = makeRowState(id, id * 5, false);
      rows.push(r);
      doms.push(mountRow(container, r));
    }}
  }} else if ("{op_kind}" === "clear-rows") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows(100);
    doms = [];
    for (let i = 0; i < rows.length; i++) doms.push(mountRow(container, rows[i]));
    for (let i = 0; i < doms.length; i++) ui.destroyNode(doms[i]);
    rows = [];
    doms = [];
  }}
}}
__out("ui-bench op-{op_kind} {framework}: checksum=" + ui.checksumHex());
"""

    # vdom: full keyed VNode tree diffing
    return header + f"""\
function h(type, key, style, prop0, text, children) {{
  return {{ type, key, style, prop0, text, children, dom: 0 }};
}}
function mountV(v, parentDom, anchor) {{
  const dom = ui.createNode(v.type);
  v.dom = dom;
  ui.setStyle(dom, v.style);
  if (v.prop0 !== null) ui.setProp(dom, 0, v.prop0);
  if (v.text !== null) ui.setText(dom, v.text);
  ui.insertBefore(parentDom, dom, anchor);
  for (let i = 0; i < v.children.length; i++) mountV(v.children[i], dom, 0);
}}
function patchSingle(oldV, newV) {{
  const dom = oldV.dom;
  newV.dom = dom;
  if (oldV.style !== newV.style) ui.setStyle(dom, newV.style);
  if (oldV.prop0 !== newV.prop0 && newV.prop0 !== null) ui.setProp(dom, 0, newV.prop0);
  if (oldV.text !== newV.text && newV.text !== null) ui.setText(dom, newV.text);
  for (let i = 0; i < newV.children.length; i++) patchSingle(oldV.children[i], newV.children[i]);
}}
function reconcileKeyed(parentDom, oldList, newList) {{
  if (newList.length === 0) {{
    for (let i = 0; i < oldList.length; i++) ui.destroyNode(oldList[i].dom);
    return;
  }}
  const oldByKey = new Map();
  for (let i = 0; i < oldList.length; i++) oldByKey.set(oldList[i].key, i);
  const matched = new Uint8Array(oldList.length);
  for (let i = 0; i < newList.length; i++) {{
    const nv = newList[i];
    const oi = oldByKey.get(nv.key);
    if (oi !== undefined) {{
      matched[oi] = 1;
      patchSingle(oldList[oi], nv);
    }} else {{
      mountV(nv, parentDom, 0);
    }}
  }}
  for (let i = 0; i < oldList.length; i++) {{
    if (matched[i] === 0) ui.destroyNode(oldList[i].dom);
  }}
  let sameOrder = oldList.length === newList.length;
  if (sameOrder) {{
    for (let i = 0; i < newList.length; i++) {{
      if (oldList[i].key !== newList[i].key) {{ sameOrder = false; break; }}
    }}
  }}
  if (!sameOrder && oldList.length > 0 && newList.length === oldList.length) {{
    let nextAnchor = 0;
    for (let i = newList.length - 1; i >= 0; i--) {{
      const dom = newList[i].dom;
      ui.insertBefore(parentDom, dom, nextAnchor);
      nextAnchor = dom;
    }}
  }}
}}
function makeRows(n) {{
  const arr = [];
  for (let i = 0; i < n; i++) arr.push({{ id: i, score: i * 5, selected: false }});
  return arr;
}}
function renderRows(rows) {{
  const out = [];
  for (let i = 0; i < rows.length; i++) {{
    const r = rows[i];
    out.push(h(0, r.id, r.selected ? 31 : 30, r.score, null, [
      h(1, 0, 3, null, "R" + r.id + ":" + r.score, []),
    ]));
  }}
  return out;
}}

let container = ui.createNode(0);
ui.setStyle(container, 5);
ui.insertBefore(1, container, 0);
let rows = makeRows({base_rows});
let prevV = [];
if ("{op_kind}" !== "create-100" && "{op_kind}" !== "create-1000") {{
  prevV = renderRows(rows);
  for (let i = 0; i < prevV.length; i++) mountV(prevV[i], container, 0);
}}

for (let step = 0; step < {rounds}; step++) {{
  if ("{op_kind}" === "create-100" || "{op_kind}" === "create-1000") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows({base_rows});
    prevV = renderRows(rows);
    for (let i = 0; i < prevV.length; i++) mountV(prevV[i], container, 0);
  }} else if ("{op_kind}" === "update-10th") {{
    const next = rows.slice();
    for (let i = 0; i < next.length; i += 10) {{
      const r = next[i];
      next[i] = {{ id: r.id, score: r.score + 7, selected: r.selected }};
    }}
    rows = next;
    const nextV = renderRows(rows);
    reconcileKeyed(container, prevV, nextV);
    prevV = nextV;
  }} else if ("{op_kind}" === "select-row") {{
    const next = rows.slice();
    const prev = step === 0 ? -1 : ((step - 1) * 7) % next.length;
    const cur = (step * 7) % next.length;
    if (prev >= 0 && prev !== cur) {{
      const r = next[prev];
      next[prev] = {{ id: r.id, score: r.score, selected: false }};
    }}
    const rc = next[cur];
    next[cur] = {{ id: rc.id, score: rc.score, selected: true }};
    rows = next;
    const nextV = renderRows(rows);
    reconcileKeyed(container, prevV, nextV);
    prevV = nextV;
  }} else if ("{op_kind}" === "swap-rows") {{
    const a = (step * 3) % 90 + 2;
    const b = rows.length - 2 - (step % 10);
    if (a !== b) {{
      const next = rows.slice();
      const tmp = next[a]; next[a] = next[b]; next[b] = tmp;
      rows = next;
      const nextV = renderRows(rows);
      reconcileKeyed(container, prevV, nextV);
      prevV = nextV;
    }}
  }} else if ("{op_kind}" === "remove-row") {{
    if (rows.length <= 20) {{
      ui.reset();
      container = ui.createNode(0);
      ui.setStyle(container, 5);
      ui.insertBefore(1, container, 0);
      rows = makeRows({base_rows});
      prevV = renderRows(rows);
      for (let i = 0; i < prevV.length; i++) mountV(prevV[i], container, 0);
    }}
    const idx = step % rows.length;
    const next = rows.slice();
    next.splice(idx, 1);
    rows = next;
    const nextV = renderRows(rows);
    reconcileKeyed(container, prevV, nextV);
    prevV = nextV;
  }} else if ("{op_kind}" === "append-100") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows(100);
    prevV = renderRows(rows);
    for (let i = 0; i < prevV.length; i++) mountV(prevV[i], container, 0);
    const next = rows.slice();
    for (let k = 0; k < 100; k++) {{
      const id = 100 + k;
      next.push({{ id, score: id * 5, selected: false }});
    }}
    rows = next;
    const nextV = renderRows(rows);
    reconcileKeyed(container, prevV, nextV);
    prevV = nextV;
  }} else if ("{op_kind}" === "clear-rows") {{
    ui.reset();
    container = ui.createNode(0);
    ui.setStyle(container, 5);
    ui.insertBefore(1, container, 0);
    rows = makeRows(100);
    prevV = renderRows(rows);
    for (let i = 0; i < prevV.length; i++) mountV(prevV[i], container, 0);
    rows = [];
    const nextV = [];
    reconcileKeyed(container, prevV, nextV);
    prevV = nextV;
  }}
}}
__out("ui-bench op-{op_kind} vdom: checksum=" + ui.checksumHex());
"""


# ---------------------------------------------------------------------------
# Stage A deciding experiments & ablations
# ---------------------------------------------------------------------------

def _ablation_source(kind: str, frames: int) -> str:
    header = "".join([_emit_print_shim(), SHARED_UI_HARNESS_TS, "const ui = __makeUiHost();\n"])

    if kind in ("exp-host-direct", "exp-host-cmdbuf"):
        use_cmdbuf = "true" if kind == "exp-host-cmdbuf" else "false"
        return header + f"""\
const nodes = new Int32Array(32);
for (let i = 0; i < 32; i++) {{
  const n = ui.createNode(0);
  ui.setStyle(n, 10);
  ui.insertBefore(1, n, 0);
  nodes[i] = n;
}}
const cmdBuf = new Int32Array(32 * 8);
for (let f = 1; f <= {frames}; f++) {{
  if ({use_cmdbuf}) {{
    let p = 0;
    for (let i = 0; i < 8; i++) {{
      const idx = (f + i) & 31;
      const id = nodes[idx];
      cmdBuf[p] = 1; cmdBuf[p + 1] = id; cmdBuf[p + 2] = 10 + ((f + i) & 3); p += 3;
      cmdBuf[p] = 2; cmdBuf[p + 1] = id; cmdBuf[p + 2] = 0; cmdBuf[p + 3] = (f + i) * 4; p += 4;
    }}
    ui.flushCommands(cmdBuf, p);
  }} else {{
    for (let i = 0; i < 8; i++) {{
      const idx = (f + i) & 31;
      const id = nodes[idx];
      ui.setStyle(id, 10 + ((f + i) & 3));
      ui.setProp(id, 0, (f + i) * 4);
    }}
  }}
}}
__out("ui-bench ablation {kind}: checksum=" + ui.checksumHex());
"""

    if kind in ("exp-write-spread", "exp-write-slot"):
        use_slot = "true" if kind == "exp-write-slot" else "false"
        return header + f"""\
interface CounterState {{
  a: number;
  b: number;
  c: number;
  d: number;
}}
function stepSpread(s: CounterState, v: number): CounterState {{
  return {{ ...s, a: s.a + 1, b: s.b + v }};
}}
function stepSlot(s: CounterState, v: number): CounterState {{
  s.a = s.a + 1;
  s.b = s.b + v;
  return s;
}}
let s: CounterState = {{ a: 0, b: 0, c: 10, d: 20 }};
const node = ui.createNode(0);
ui.insertBefore(1, node, 0);
for (let f = 1; f <= {frames}; f++) {{
  if ({use_slot}) s = stepSlot(s, f & 7);
  else s = stepSpread(s, f & 7);
  if ((f & 63) === 0) ui.setProp(node, 0, s.a + s.b);
}}
__out("ui-bench ablation {kind}: checksum=" + ui.checksumHex());
"""

    if kind in ("exp-text-uncached", "exp-text-slot-guard"):
        guarded = "true" if kind == "exp-text-slot-guard" else "false"
        return header + f"""\
const labels = new Int32Array(16);
const cachedNum = new Float64Array(16);
cachedNum.fill(NaN);
for (let i = 0; i < 16; i++) {{
  const n = ui.createNode(1);
  ui.insertBefore(1, n, 0);
  labels[i] = n;
}}
for (let f = 1; f <= {frames}; f++) {{
  for (let i = 0; i < 16; i++) {{
    const val = ((f >> 4) + i) | 0;
    if ({guarded}) {{
      if (cachedNum[i] !== val) {{
        cachedNum[i] = val;
        ui.setText(labels[i], "BPM " + val);
      }}
    }} else {{
      ui.setText(labels[i], "BPM " + val);
    }}
  }}
}}
__out("ui-bench ablation {kind}: checksum=" + ui.checksumHex());
"""

    # exp-dirty-on vs exp-dirty-off
    use_dirty = "true" if kind == "exp-dirty-on" else "false"
    return header + f"""\
interface PanelState {{
  p0: number; p1: number; p2: number; p3: number;
  p4: number; p5: number; p6: number; p7: number;
}}
const nodes = new Int32Array(64);
const slots = new Float64Array(64);
slots.fill(NaN);
for (let i = 0; i < 64; i++) {{
  const n = ui.createNode(0);
  ui.setProp(n, 0, 0);
  ui.insertBefore(1, n, 0);
  nodes[i] = n;
  slots[i] = 0;
}}
function updateP0(s: PanelState, v: number): PanelState {{
  return {{ ...s, p0: v }};
}}
function patchPanel(base: number, val: number): void {{
  for (let k = 0; k < 8; k++) {{
    const computed = val + k * 3;
    const idx = base + k;
    if (slots[idx] !== computed) {{
      slots[idx] = computed;
      ui.setProp(nodes[idx], 0, computed);
    }}
  }}
}}
let state: PanelState = {{ p0: 1, p1: 2, p2: 3, p3: 4, p4: 5, p5: 6, p6: 7, p7: 8 }};
for (let k = 0; k < 8; k++) patchPanel(k * 8, k + 1);

for (let f = 1; f <= {frames}; f++) {{
  state = updateP0(state, f);
  const dirty = 1;
  if (!{use_dirty} || (dirty & 1) !== 0) patchPanel(0, state.p0);
  if (!{use_dirty} || (dirty & 2) !== 0) patchPanel(8, state.p1);
  if (!{use_dirty} || (dirty & 4) !== 0) patchPanel(16, state.p2);
  if (!{use_dirty} || (dirty & 8) !== 0) patchPanel(24, state.p3);
  if (!{use_dirty} || (dirty & 16) !== 0) patchPanel(32, state.p4);
  if (!{use_dirty} || (dirty & 32) !== 0) patchPanel(40, state.p5);
  if (!{use_dirty} || (dirty & 64) !== 0) patchPanel(48, state.p6);
  if (!{use_dirty} || (dirty & 128) !== 0) patchPanel(56, state.p7);
}}
__out("ui-bench ablation {kind}: checksum=" + ui.checksumHex());
"""


def all_cases() -> list[UiCase]:
    cases: list[UiCase] = []
    for app in ("hero", "stats", "music"):
        for fw in FRAMEWORKS:
            cases.append(UiCase(
                case_name=f"ui-app-{app}-{fw}",
                group="applications",
                workload=app,
                variant=fw,
                is_typescript=(fw == "perceus-ui"),
                iterations=2400,
                smoke_iterations=24,
                source_fn=lambda n, a=app, f=fw: _app_workload_source(a, f, n),
            ))
    op_iters = {
        "create-100": (180, 4),
        "create-1000": (24, 2),
        "update-10th": (1600, 20),
        "select-row": (2400, 24),
        "swap-rows": (1600, 20),
        "remove-row": (800, 25),
        "append-100": (140, 4),
        "clear-rows": (180, 4),
    }
    for op, (full_n, smoke_n) in op_iters.items():
        for fw in FRAMEWORKS:
            cases.append(UiCase(
                case_name=f"ui-op-{op}-{fw}",
                group="operations",
                workload=op,
                variant=fw,
                is_typescript=(fw == "perceus-ui"),
                iterations=full_n,
                smoke_iterations=smoke_n,
                source_fn=lambda n, o=op, f=fw: _op_workload_source(o, f, n),
            ))
    ablations = (
        ("exp-host-direct", "host-encoding", 6000, 40),
        ("exp-host-cmdbuf", "host-encoding", 6000, 40),
        ("exp-write-spread", "scalar-write", 40000, 128),
        ("exp-write-slot", "scalar-write", 40000, 128),
        ("exp-text-uncached", "dynamic-text", 4000, 48),
        ("exp-text-slot-guard", "dynamic-text", 4000, 48),
        ("exp-dirty-on", "dirty-bits", 6000, 40),
        ("exp-dirty-off", "dirty-bits", 6000, 40),
    )
    for name, pair, full_n, smoke_n in ablations:
        cases.append(UiCase(
            case_name=f"ui-{name}",
            group="ablations",
            workload=pair,
            variant=name,
            is_typescript=True,
            iterations=full_n,
            smoke_iterations=smoke_n,
            source_fn=lambda n, k=name: _ablation_source(k, n),
        ))
    return cases


def select_cases(group: str) -> list[UiCase]:
    if group not in GROUPS:
        raise ValueError(f"unknown ui benchmark group: {group}")
    cases = all_cases()
    if group == "all":
        return cases
    return [c for c in cases if c.group == group]


def _compute_expected_stdout(path: Path, oracle_cmd: list[str]) -> str:
    res = subprocess.run(
        [*oracle_cmd, str(path)],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(
            f"oracle failed on {path.name} (exit {res.returncode}): {res.stderr.strip()}"
        )
    return res.stdout


def _extract_checksum(stdout: str) -> str:
    match = re.search(r"checksum=(0x[0-9a-f]{16})", stdout)
    if not match:
        raise ValueError(f"missing checksum in workload output: {stdout!r}")
    return match.group(1)


def build_workloads(
    output: Path,
    group: str = "all",
    smoke: bool = False,
    oracle_cmd: list[str] | None = None,
) -> dict:
    output = output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    cases = select_cases(group)

    if oracle_cmd is None:
        node = shutil.which("node")
        if node:
            oracle_cmd = [node]
        else:
            bun = shutil.which("bun") or "/Users/eric/.vite-plus/bin/bun"
            if Path(bun).is_file():
                oracle_cmd = [bun]
            else:
                raise RuntimeError("neither node nor bun found to compute reference checksums")

    manifest_items = []
    checksums_by_workload: dict[tuple[str, str], dict[str, str]] = {}

    for case in cases:
        iters = case.smoke_iterations if smoke else case.iterations
        ext = ".ts" if case.is_typescript else ".js"
        file_path = output / f"{case.case_name}{ext}"
        source = case.source_fn(iters)
        file_path.write_text(source)

        expected = _compute_expected_stdout(file_path, oracle_cmd)
        checksum = _extract_checksum(expected)
        checksums_by_workload.setdefault((case.group, case.workload), {})[case.variant] = checksum

        manifest_items.append({
            "case": case.case_name,
            "group": case.group,
            "workload": case.workload,
            "variant": case.variant,
            "size": iters,
            "path": str(file_path),
            "sha256": digest(file_path),
            "expected": expected,
            "checksum": checksum,
        })

    # Verify cross-framework semantic equivalence: for every shared workload,
    # Perceus-UI, Signals, Vapor, and VDOM MUST produce the exact same scene tree!
    for (grp, wk), variants in checksums_by_workload.items():
        distinct = set(variants.values())
        if len(distinct) != 1:
            raise ValueError(
                f"scene checksum mismatch across variants for {grp}/{wk}: {variants}"
            )

    manifest = {
        "schema": 1,
        "suite": "perceus-ui",
        "group": group,
        "smoke": smoke,
        "generator_sha256": digest(__file__),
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
            "median_instructions": statistics.median(instrs) if len(instrs) == len(group) and instrs else None,
            "median_rss_bytes": statistics.median(rss) if rss else None,
        }
    return metrics


def _geomean(values: list[float]) -> float | None:
    clean = [v for v in values if v and v > 0]
    if not clean:
        return None
    return math.exp(sum(math.log(v) for v in clean) / len(clean))


def evaluate_and_format_table(
    results: dict,
    image_sizes: dict[str, int] | None = None,
    gc_report: dict[str, dict] | None = None,
    gate: str | None = None,
    max_update_ratio: float = 0.50,
    max_mount_ratio: float = 0.70,
) -> tuple[str, bool]:
    workloads_meta = {
        w["case"]: w for w in results["metadata"]["workloads"]
    }
    metrics = _case_metrics(results)
    has_instr = any(m["median_instructions"] is not None for m in metrics.values())
    metric_label = "Retired instructions" if has_instr else "Wall time (ms)"

    lines: list[str] = [
        "# Perceus-UI benchmark report",
        "",
        f"- Deciding metric: {metric_label}",
        "",
    ]

    def primary_val(case_name: str) -> float | None:
        m = metrics.get(case_name)
        if not m:
            return None
        return m["median_instructions"] if has_instr else m["median_wall_ms"]

    # 1. Framework comparison table (applications + operations)
    shared_rows: dict[tuple[str, str], dict[str, str]] = {}
    for case_name, meta in workloads_meta.items():
        grp = meta.get("group", "")
        if grp in ("applications", "operations"):
            shared_rows.setdefault((grp, meta["workload"]), {})[meta["variant"]] = case_name

    update_ratios: list[float] = []
    mount_ratios: list[float] = []

    if shared_rows:
        lines += [
            "## Framework comparison (same quickjs-oxide engine)",
            "",
            "| Group | Workload | Perceus-UI | Signals | Vapor | VDOM | Perceus-UI / best control |",
            "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
        ]
        for (grp, wk), variants in sorted(shared_rows.items()):
            vals = {fw: primary_val(variants.get(fw, "")) for fw in FRAMEWORKS}
            controls = [vals[fw] for fw in ("signals", "vapor", "vdom") if vals[fw] is not None]
            pui = vals["perceus-ui"]
            best_ctrl = min(controls) if controls else None
            ratio = (pui / best_ctrl) if (pui is not None and best_ctrl) else None
            if ratio is not None:
                if wk in MOUNT_WORKLOADS:
                    mount_ratios.append(ratio)
                elif wk in UPDATE_WORKLOADS:
                    update_ratios.append(ratio)

            def fmt(v: float | None) -> str:
                if v is None:
                    return "n/a"
                return f"{int(round(v)):,}" if has_instr else f"{v:.2f} ms"

            ratio_str = f"×{ratio:.3f}" if ratio is not None else "n/a"
            lines.append(
                f"| {grp} | `{wk}` | {fmt(vals['perceus-ui'])} | {fmt(vals['signals'])} "
                f"| {fmt(vals['vapor'])} | {fmt(vals['vdom'])} | **{ratio_str}** |"
            )

        gm_update = _geomean(update_ratios)
        gm_mount = _geomean(mount_ratios)
        lines.append("")
        if gm_update is not None:
            lines.append(f"- Geometric mean update ratio vs best control: **×{gm_update:.3f}**")
        if gm_mount is not None:
            lines.append(f"- Geometric mean mount ratio vs best control: **×{gm_mount:.3f}**")
        lines.append("")

    # 2. Ablations & Stage A deciding experiments
    ablation_pairs = [
        ("host-encoding", "ui-exp-host-direct", "ui-exp-host-cmdbuf", "Direct host calls vs Int32Array command buffer"),
        ("scalar-write", "ui-exp-write-spread", "ui-exp-write-slot", "Spread with reuse check vs direct slot write"),
        ("dynamic-text", "ui-exp-text-uncached", "ui-exp-text-slot-guard", "Uncached formatted string vs number-slot guard"),
        ("dirty-bits", "ui-exp-dirty-off", "ui-exp-dirty-on", "Dirty-bit subtree skipping OFF vs ON"),
    ]
    present_ablations = [
        row for row in ablation_pairs
        if row[1] in workloads_meta and row[2] in workloads_meta
    ]
    if present_ablations:
        lines += [
            "## Deciding experiments and ablations",
            "",
            "| Experiment | Baseline A | Candidate B | B / A | Conclusion |",
            "| --- | ---: | ---: | ---: | --- |",
        ]
        for label, case_a, case_b, desc in present_ablations:
            va = primary_val(case_a)
            vb = primary_val(case_b)
            ratio = (vb / va) if (va and vb) else None
            fa = (f"{int(round(va)):,}" if has_instr else f"{va:.2f} ms") if va else "n/a"
            fb = (f"{int(round(vb)):,}" if has_instr else f"{vb:.2f} ms") if vb else "n/a"
            rs = f"×{ratio:.3f}" if ratio else "n/a"
            winner = "B wins" if (ratio is not None and ratio < 0.98) else ("A wins / tie" if ratio is not None else "n/a")
            lines.append(f"| `{label}` ({desc}) | {fa} | {fb} | {rs} | {winner} |")
        lines.append("")

    # 3. Shipped bytecode image sizes (.oxc)
    size_ratio = None
    if image_sizes:
        lines += [
            "## Shipped `.oxc` image sizes (`hero` application)",
            "",
            "| Variant | `.oxc` bytes |",
            "| --- | ---: |",
        ]
        for fw in FRAMEWORKS:
            key = f"ui-app-hero-{fw}"
            if key in image_sizes:
                lines.append(f"| `{fw}` | {image_sizes[key]:,} B |")
        pui_sz = image_sizes.get("ui-app-hero-perceus-ui")
        ctrl_sz = [image_sizes[f"ui-app-hero-{fw}"] for fw in ("signals", "vapor", "vdom") if f"ui-app-hero-{fw}" in image_sizes]
        if pui_sz and ctrl_sz:
            size_ratio = pui_sz / min(ctrl_sz)
            lines.append("")
            lines.append(f"- Shipped size ratio vs smallest control: **×{size_ratio:.3f}**")
        lines.append("")

    # 4. Steady-state GC / memory telemetry
    steady_gc_ok = True
    if gc_report:
        lines += [
            "## Steady-state memory and collector telemetry",
            "",
            "| Case | GC collections | Live bytes | Peak RSS bytes |",
            "| --- | ---: | ---: | ---: |",
        ]
        for case_name, rep in sorted(gc_report.items()):
            gcs = rep.get("gc_collections", 0)
            if case_name.endswith("-perceus-ui") and "remove-row" not in case_name and "append-100" not in case_name and "create-" not in case_name and "clear-" not in case_name:
                if gcs > 0:
                    steady_gc_ok = False
            rss_b = (metrics.get(case_name) or {}).get("median_rss_bytes")
            rss_str = f"{int(rss_b):,}" if rss_b else "n/a"
            lines.append(f"| `{case_name}` | {gcs} | {rep.get('live_bytes', 0):,} | {rss_str} |")
        lines.append("")

    passed = True
    if gate == "release":
        gm_upd = _geomean(update_ratios)
        gm_mnt = _geomean(mount_ratios)
        upd_ok = gm_upd is not None and gm_upd <= max_update_ratio
        mnt_ok = gm_mnt is None or gm_mnt <= max_mount_ratio
        passed = upd_ok and mnt_ok and steady_gc_ok
        lines += [
            "## Release gates",
            "",
            f"- Update ratio gate (<= ×{max_update_ratio:.2f} best control): "
            + (f"×{gm_upd:.3f} ({'pass' if upd_ok else 'FAIL'})" if gm_upd is not None else "FAIL (no data)"),
            f"- Mount ratio gate (<= ×{max_mount_ratio:.2f} best control): "
            + (f"×{gm_mnt:.3f} ({'pass' if mnt_ok else 'FAIL'})" if gm_mnt is not None else "skipped"),
            f"- Steady-state periodic updates forced GC collections (== 0): {'pass' if steady_gc_ok else 'FAIL'}",
            "",
        ]

    return "\n".join(lines), passed


def _parse_memory_report(stderr_text: str) -> dict:
    gcs = 0
    live = 0
    m_gc = re.search(r"collections[:=\s]+(\d+)", stderr_text, re.IGNORECASE)
    if m_gc:
        gcs = int(m_gc.group(1))
    m_live = re.search(r"live[_\s]+bytes[:=\s]+(\d+)", stderr_text, re.IGNORECASE)
    if m_live:
        live = int(m_live.group(1))
    return {"gc_collections": gcs, "live_bytes": live}


def _cmd_build(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ui build")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--group", choices=GROUPS, default="all")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--oracle", default=None, help="JS/TS oracle executable (e.g. node)")
    args = parser.parse_args(argv)
    oracle_cmd = [args.oracle] if args.oracle else None
    manifest = build_workloads(args.output, group=args.group, smoke=args.smoke, oracle_cmd=oracle_cmd)
    count = len(manifest["metadata"]["workloads"]["workloads"])
    print(f"Generated {count} Perceus-UI benchmark workloads in {args.output}")
    return 0


def _cmd_table(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ui table")
    parser.add_argument("results", type=Path)
    parser.add_argument("--gate", choices=["release"], default=None)
    parser.add_argument("--max-update-ratio", type=float, default=0.50)
    parser.add_argument("--max-mount-ratio", type=float, default=0.70)
    args = parser.parse_args(argv)
    payload = json.loads(args.results.read_text())
    text, passed = evaluate_and_format_table(
        payload,
        image_sizes=payload.get("image_sizes"),
        gc_report=payload.get("gc_report"),
        gate=args.gate,
        max_update_ratio=args.max_update_ratio,
        max_mount_ratio=args.max_mount_ratio,
    )
    sys.stdout.write(text)
    return 0 if passed else 1


def _cmd_sweep(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="bench.py ui sweep")
    parser.add_argument("--qjs", type=Path, required=True, help="release qjs binary")
    parser.add_argument("--qjsc", type=Path, default=None, help="optional release qjsc binary for .oxc size check")
    parser.add_argument("--output", type=Path, required=True, help="new output directory")
    parser.add_argument("--group", choices=GROUPS, default="all")
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--cpu", type=int, default=None)
    parser.add_argument("--no-counters", action="store_true")
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--gate", choices=["release"], default=None)
    args = parser.parse_args(argv)

    qjs = args.qjs.resolve()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)

    workloads_dir = output / "workloads"
    build_workloads(workloads_dir, group=args.group, smoke=args.smoke, oracle_cmd=[str(qjs)])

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

    with contextlib.redirect_stdout(io.StringIO()):
        run_status = runner.main(run_args)

    results = json.loads((output / "run" / "results.json").read_text())

    # Optional .oxc shipped image size comparison on hero app
    image_sizes: dict[str, int] = {}
    if args.qjsc is not None and args.qjsc.is_file():
        qjsc = args.qjsc.resolve()
        images_dir = output / "images"
        images_dir.mkdir()
        for item in results["metadata"]["workloads"]:
            if item["case"].startswith("ui-app-hero-"):
                out_oxc = images_dir / f"{item['case']}.oxc"
                cmd = [str(qjsc), "-o", str(out_oxc)]
                if item["path"].endswith(".ts"):
                    cmd.append("--typescript")
                cmd.append(item["path"])
                res = subprocess.run(cmd, capture_output=True, text=True, check=False)
                if res.returncode == 0 and out_oxc.is_file():
                    image_sizes[item["case"]] = out_oxc.stat().st_size

    # Steady-state GC collection probe on application workloads
    gc_report: dict[str, dict] = {}
    for item in results["metadata"]["workloads"]:
        if item.get("group") == "applications":
            res = subprocess.run(
                [str(qjs), "--memory-report", item["path"]],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            if res.returncode == 0:
                gc_report[item["case"]] = _parse_memory_report(res.stderr + "\n" + res.stdout)

    results["image_sizes"] = image_sizes
    results["gc_report"] = gc_report
    results["qjs_binary"] = binary_metadata(qjs)
    results["host_machine"] = machine_metadata()
    (output / "results.json").write_text(json.dumps(results, indent=2) + "\n")

    summary_md, gate_ok = evaluate_and_format_table(
        results,
        image_sizes=image_sizes or None,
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
