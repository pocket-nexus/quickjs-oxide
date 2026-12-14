#![cfg(feature = "ui")]
//! Differential tests for generated JSX, transactions and adversarial UI programs.
//! Compare the optimized backend with the reference backend on `TreeUiHost`.

#[path = "ui_fuzzer/transactions.rs"]
mod transactions;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use quickjs_oxide::engine::api::ui::{
    HostEncoding, UiBuildOptions, UiCheckOptions, build_ui_entry, build_ui_reference_entry, ui_host,
};

// ============================================================================
// Shared Protocol v1 Differential Harness (`TreeUiHost` + `LinearAppDriver`)
// ============================================================================

struct DiffHost {
    rt: oxide_core::Runtime,
    drv: ui_host::LinearAppDriver<ui_host::TreeUiHost>,
    tick: u64,
}

impl DiffHost {
    fn mount(oxc: &[u8]) -> Self {
        let mut rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
        let host = ui_host::TreeUiHost::with_viewport(466, 466);
        let mut drv = ui_host::LinearAppDriver::with_config(host, (466, 466), 60);
        drv.install(&mut rt).unwrap();
        if let Err(t) = rt.run_image(oxc).unwrap() {
            panic!("run_image threw: {:?}", rt.thrown_summary(t.0));
        }
        drv.mount(&mut rt).unwrap();
        Self { rt, drv, tick: 1 }
    }

    fn checksum(&self) -> u64 {
        self.drv.scene_checksum()
    }

    fn live_nodes(&self) -> usize {
        self.drv.backend().live_node_count()
    }

    fn mounted_nodes(&self) -> usize {
        self.drv.backend().mounted_node_count()
    }

    fn detached_nodes(&self) -> usize {
        self.live_nodes().saturating_sub(self.mounted_nodes())
    }

    fn encode_model(&mut self) -> String {
        self.drv.encode_model(&mut self.rt).unwrap()
    }

    fn dump(&self) -> String {
        self.drv.backend().dump_tree()
    }

    fn visible_text(&self) -> String {
        self.drv.backend().collect_visible_text()
    }

    fn run_tick(&mut self, buttons: u32) -> ui_host::TickOutcome {
        let t = self.tick;
        self.tick += 1;
        let inp = ui_host::TickInput::buttons(t, buttons);
        self.drv.tick(&mut self.rt, inp).unwrap()
    }

    fn find_debug_nodes(&mut self, name: &str) -> Vec<u32> {
        self.rt
            .scope(|scope| {
                let g = scope.global_object();
                let ui = scope.get_str(g, "ui").ok()?;
                let ui_obj = scope.root_object(ui.get().as_object()?);
                let drv = scope.get_str(ui_obj.get(), "__pui_driver").ok()?;
                let drv_obj = scope.root_object(drv.get().as_object()?);
                let find_all = scope.get_str(drv_obj.get(), "findAllByDebugName").ok()?;
                let arg = scope.new_string(name).ok()?;
                let arr = scope.call(find_all.get(), drv.get(), &[arg.get()]).ok()?;
                let arr_obj = scope.root_object(arr.get().as_object()?);
                let len_v = scope.get_str(arr_obj.get(), "length").ok()?;
                let len = len_v.get().as_int32().unwrap_or(0).max(0) as usize;
                let mut out = Vec::with_capacity(len);
                for i in 0..len {
                    let key = i.to_string();
                    if let Ok(el) = scope.get_str(arr_obj.get(), &key)
                        && let Some(id) = el.get().as_int32()
                        && id > 0
                    {
                        out.push(id as u32);
                    }
                }
                Some(out)
            })
            .unwrap_or_default()
    }

    fn press_debug_name(&mut self, name: &str) -> bool {
        self.press_nth_debug_name(name, 0)
    }

    fn press_nth_debug_name(&mut self, name: &str, nth: usize) -> bool {
        let matches = self.find_debug_nodes(name);
        let Some(&nid) = matches.get(nth) else {
            return false;
        };
        let t_down = self.tick;
        self.tick += 1;
        let down = ui_host::TouchContact {
            contact_id: 0,
            x: 10,
            y: 10,
            phase: ui_host::TouchPhase::Down,
            cancelled: false,
        }
        .pack();
        let inp_down = ui_host::TickInput::with_touches(t_down, 0, vec![down], vec![nid as i32]);
        let t_up = self.tick;
        self.tick += 1;
        // Protocol v1 touch UP edge is signaled by the contact being absent on the next tick.
        let inp_up = ui_host::TickInput::buttons(t_up, 0);
        for input in [inp_down, inp_up] {
            let out = self.drv.tick(&mut self.rt, input).unwrap();
            assert!(
                out.step_error.is_none() && out.view_error.is_none(),
                "unexpected error pressing {name}[{nth}]: {out:?}"
            );
        }
        true
    }
}

struct DiffPair {
    opt: DiffHost,
    ref_: DiffHost,
}

impl DiffPair {
    fn build_and_mount(src: &str, strict: bool, encoding: HostEncoding) -> Self {
        let entry = PathBuf::from("/virtual/app.tsx");
        let mut vfs = BTreeMap::new();
        vfs.insert(entry, src.to_owned());
        Self::build_and_mount_vfs(vfs, strict, encoding)
    }

    fn build_and_mount_vfs(
        vfs: BTreeMap<PathBuf, String>,
        strict: bool,
        encoding: HostEncoding,
    ) -> Self {
        let opts = UiBuildOptions {
            check: UiCheckOptions {
                virtual_files: Some(vfs),
                strict_mode: strict,
                ..UiCheckOptions::default()
            },
            host_encoding: encoding,
            ..UiBuildOptions::default()
        };
        let opt_prod = build_ui_entry(Path::new("/virtual/app.tsx"), &opts)
            .unwrap_or_else(|e| panic!("Optimized build failed (strict={strict}):\n{e:#?}"));
        let ref_prod = build_ui_reference_entry(Path::new("/virtual/app.tsx"), &opts)
            .unwrap_or_else(|e| panic!("Reference build failed (strict={strict}):\n{e:#?}"));
        let mut pair = Self {
            opt: DiffHost::mount(&opt_prod.oxc_bytes),
            ref_: DiffHost::mount(&ref_prod.oxc_bytes),
        };
        pair.assert_sync("initial-mount");
        pair
    }

    fn assert_sync(&mut self, step: &str) {
        let opt = self
            .opt
            .drv
            .capture_replacement_snapshot(&mut self.opt.rt)
            .unwrap();
        let reference = self
            .ref_
            .drv
            .capture_replacement_snapshot(&mut self.ref_.rt)
            .unwrap();
        assert_eq!(
            opt.encoded_model, reference.encoded_model,
            "{step}: model divergence!"
        );
        assert_eq!(
            opt.workspaces_json.as_deref().unwrap_or("[]"),
            reference.workspaces_json.as_deref().unwrap_or("[]"),
            "{step}: workspace divergence!"
        );
        assert_eq!(
            self.opt.checksum(),
            self.ref_.checksum(),
            "{step}: scene checksum divergence!\nOPT:\n{}\nREF:\n{}",
            self.opt.dump(),
            self.ref_.dump()
        );
        assert_eq!(
            self.opt.live_nodes(),
            self.ref_.live_nodes(),
            "{step}: live node count divergence (opt={} vs ref={})!\nOPT:\n{}\nREF:\n{}",
            self.opt.live_nodes(),
            self.ref_.live_nodes(),
            self.opt.dump(),
            self.ref_.dump()
        );
        assert_eq!(
            self.opt.mounted_nodes(),
            self.ref_.mounted_nodes(),
            "{step}: mounted node count divergence (opt={} vs ref={})!\nOPT:\n{}\nREF:\n{}",
            self.opt.mounted_nodes(),
            self.ref_.mounted_nodes(),
            self.opt.dump(),
            self.ref_.dump()
        );
        assert_eq!(
            self.opt.detached_nodes(),
            self.ref_.detached_nodes(),
            "{step}: detached node count divergence (opt={} vs ref={})!",
            self.opt.detached_nodes(),
            self.ref_.detached_nodes()
        );
    }

    fn press(&mut self, name: &str) -> bool {
        let a = self.opt.press_debug_name(name);
        let b = self.ref_.press_debug_name(name);
        assert_eq!(
            a,
            b,
            "press({name}) debugName presence mismatch (opt={a} vs ref={b})\nOPT:\n{}\nREF:\n{}",
            self.opt.dump(),
            self.ref_.dump()
        );
        self.assert_sync(&format!("press({name})"));
        a
    }

    fn press_nth(&mut self, name: &str, nth: usize) -> bool {
        let a = self.opt.press_nth_debug_name(name, nth);
        let b = self.ref_.press_nth_debug_name(name, nth);
        assert_eq!(
            a, b,
            "press_nth({name}, {nth}) presence mismatch (opt={a} vs ref={b})"
        );
        self.assert_sync(&format!("press_nth({name}, {nth})"));
        a
    }

    fn tick(&mut self, buttons: u32, label: &str) -> (ui_host::TickOutcome, ui_host::TickOutcome) {
        let opt = self.opt.run_tick(buttons);
        let reference = self.ref_.run_tick(buttons);
        // A recovered exception still returns Ok and may leave the scene unchanged.
        // Compare error presence, since the two backends can format errors differently.
        assert_eq!(
            (opt.step_error.is_some(), opt.recovered_from_error),
            (
                reference.step_error.is_some(),
                reference.recovered_from_error
            ),
            "{label}: step outcome divergence! opt={opt:?} ref={reference:?}"
        );
        assert!(
            opt.view_error.is_none() && reference.view_error.is_none(),
            "{label}: view failed! opt={opt:?} ref={reference:?}"
        );
        self.assert_sync(label);
        (opt, reference)
    }
}

#[test]
fn compiled_frame_step_defaults_to_zero_allocations() {
    let rows = (0..64)
        .map(|n| format!("{{n:{n}}}"))
        .collect::<Vec<_>>()
        .join(",");
    let src = format!(
        r#"
import {{defineApp, tx, Text, type Draft, type Focus, type Sub}} from "perceus-ui";
interface Row {{n: number}}
interface Model {{items: Row[]; n: number}}
function init(): Model {{return {{n: 0, items: [{rows}]}};}}
const next = tx((m: Draft<Model>) => {{m.n++;}});
function subscriptions(m: Focus<Model>, sub: Sub) {{sub.frame(() => next(m));}}
function App(m: Focus<Model>) {{return <Text>{{m.items.length}}</Text>;}}
export default defineApp({{init, view: App, subscriptions}});
"#
    );
    let entry = PathBuf::from("/virtual/app.tsx");
    let mut opts = UiBuildOptions::default();
    opts.check.virtual_files = Some(BTreeMap::from([(entry.clone(), src)]));
    let image = build_ui_entry(&entry, &opts).unwrap();
    let mut host = DiffHost::mount(&image.oxc_bytes);
    assert!(!host.drv.dev_atomic_mode());
    for _ in 0..10 {
        host.run_tick(0);
    }
    let before = host.rt.telemetry();
    for _ in 0..500 {
        let tick = host.run_tick(0);
        assert!(tick.did_step && tick.step_error.is_none() && tick.view_error.is_none());
    }
    let after = host.rt.telemetry();
    assert_eq!(after.alloc_count, before.alloc_count);
    assert_eq!(after.gc_collections, before.gc_collections);
    assert!(host.encode_model().contains(r#""n":510"#));
}

// ============================================================================
// Adversarial Matrix 1: String-Keyed <For>, Dynamic `where`, All DraftArray
// Mutations, Nested 2D <For>, <Index> (Model + Buffer), and `find(...)`
// ============================================================================

#[test]
fn adversarial_matrix_1_string_keyed_filtered_nested_for_index_and_find() {
    let src = r#"
import {
  defineApp, tx, buffer, find, count, sum,
  View, Text, Show, For, Index,
  type Draft, type Focus,
} from "perceus-ui";

interface Item {
  code: string;
  label: string;
  active: boolean;
  val: number;
}

interface Group {
  id: number;
  title: string;
  members: Item[];
}

interface Model {
  filter: "all" | "active" | "done";
  selectedCode: string;
  showLists: boolean;
  items: Item[];
  groups: Group[];
  nums: number[];
  nextN: number;
}

const waveBuf = buffer(Float32Array, 4);

function init(): Model {
  waveBuf[0] = 10;
  waveBuf[1] = 20;
  waveBuf[2] = 30;
  waveBuf[3] = 40;
  return {
    filter: "all",
    selectedCode: "k2",
    showLists: true,
    items: [
      { code: "k1", label: "one", active: true, val: 10 },
      { code: "k2", label: "two", active: false, val: 20 },
      { code: "k3", label: "three", active: true, val: 30 },
      { code: "k4", label: "four", active: false, val: 40 },
    ],
    groups: [
      {
        id: 1,
        title: "G1",
        members: [
          { code: "g1a", label: "alpha", active: true, val: 1 },
          { code: "g1b", label: "beta", active: false, val: 2 },
        ],
      },
      {
        id: 2,
        title: "G2",
        members: [
          { code: "g2a", label: "gamma", active: true, val: 3 },
        ],
      },
    ],
    nums: [5, 10, 15],
    nextN: 5,
  };
}

const cycleFilter = tx((d: Draft<Model>) => {
  d.filter = d.filter === "all" ? "active" : d.filter === "active" ? "done" : "all";
});
const toggleLists = tx((d: Draft<Model>) => { d.showLists = !d.showLists; });
const selectCode = tx((d: Draft<Model>, code: string) => { d.selectedCode = code; });
const toggleItem = tx((it: Draft<Item>) => {
  it.active = !it.active;
  it.val = it.val + 1;
});
const unshiftItem = tx((d: Draft<Model>) => {
  const n = d.nextN;
  d.items.unshift({ code: "k" + n, label: "head-" + n, active: (n % 2) === 1, val: n * 10 });
  d.nextN = n + 1;
});
const shiftItem = tx((d: Draft<Model>) => {
  if (d.items.length > 0) d.items.shift();
});
const spliceMid = tx((d: Draft<Model>) => {
  const n = d.nextN;
  if (d.items.length >= 2) {
    d.items.splice(1, 1, { code: "s" + n, label: "spliced-" + n, active: true, val: n });
    d.nextN = n + 1;
  }
});
const swapEnds = tx((d: Draft<Model>) => {
  const n = d.items.length;
  if (n >= 2) d.items.swap(0, n - 1);
});
const moveLastToFirst = tx((d: Draft<Model>) => {
  const n = d.items.length;
  if (n >= 2) d.items.move(n - 1, 0);
});
const clearItems = tx((d: Draft<Model>) => { d.items.clear(); });
const refillItems = tx((d: Draft<Model>) => {
  const n = d.nextN;
  d.items.push({ code: "r" + n, label: "refill-a", active: true, val: 1 });
  d.items.push({ code: "r" + (n + 1), label: "refill-b", active: false, val: 2 });
  d.nextN = n + 2;
});
const swapGroups = tx((d: Draft<Model>) => {
  if (d.groups.length >= 2) d.groups.swap(0, 1);
});
const pushGroupMember = tx((g: Draft<Group>) => {
  const idx = g.members.length + 1;
  g.members.push({ code: g.title + "-" + idx, label: "m" + idx, active: true, val: idx * 5 });
});
const popGroupMember = tx((g: Draft<Group>) => {
  if (g.members.length > 0) g.members.pop();
});
const mutateNumsAndBuf = tx((d: Draft<Model>) => {
  if (d.nums.length < 5) {
    d.nums.push(d.nums.length * 7 + 1);
  } else {
    d.nums.pop();
    d.nums.pop();
  }
  waveBuf[0] = waveBuf[0]! + 3;
  waveBuf[2] = waveBuf[2]! + 5;
});

function App(m: Focus<Model>) {
  const found = find(m.items, (it) => it.code === m.selectedCode);
  const activeCount = count(m.items, (it) => it.active);
  const totalVal = sum(m.items, (it) => it.val);
  return (
    <View class="flex flex-col p-2 gap-1 bg-slate-900">
      <View class="flex flex-row gap-1">
        <View debugName="btn-filter" onPress={() => cycleFilter(m)}><Text>flt</Text></View>
        <View debugName="btn-lists" onPress={() => toggleLists(m)}><Text>lists</Text></View>
        <View debugName="btn-unshift" onPress={() => unshiftItem(m)}><Text>unsh</Text></View>
        <View debugName="btn-shift" onPress={() => shiftItem(m)}><Text>sh</Text></View>
        <View debugName="btn-splice" onPress={() => spliceMid(m)}><Text>spl</Text></View>
        <View debugName="btn-swap" onPress={() => swapEnds(m)}><Text>swp</Text></View>
        <View debugName="btn-move" onPress={() => moveLastToFirst(m)}><Text>mv</Text></View>
        <View debugName="btn-clear" onPress={() => clearItems(m)}><Text>clr</Text></View>
        <View debugName="btn-refill" onPress={() => refillItems(m)}><Text>ref</Text></View>
        <View debugName="btn-gswap" onPress={() => swapGroups(m)}><Text>gswp</Text></View>
        <View debugName="btn-nums" onPress={() => mutateNumsAndBuf(m)}><Text>nums</Text></View>
        <View debugName="btn-sel-k3" onPress={() => selectCode(m, "k3")}><Text>k3</Text></View>
      </View>

      <Text class="text-xs text-white" debugName="summary">
        {`flt=${m.filter} sel=${found?.label ?? "none"}#${found?.val ?? -1} act=${activeCount} sum=${totalVal}`}
      </Text>

      <Show when={m.showLists}>
        <For
          each={m.items}
          key={(it) => it.code}
          where={(it) => m.filter === "all" || (m.filter === "active" ? it.active : !it.active)}
          fallback={
            <>
              <Text class="text-xs text-slate-400">empty-a</Text>
              <Text class="text-xs text-slate-500">empty-b</Text>
            </>
          }
        >
          {(item, idx) => (
            <>
              <View
                debugName="str-row"
                class={`p-1 ${item.active ? "bg-emerald-700" : "bg-slate-700"}`}
                onPress={() => toggleItem(item)}
              >
                <Text>{`${idx}:${item.code}=${item.label}(${item.val})`}</Text>
              </View>
              <Text class="text-xs text-slate-500">{`sub-${item.code}`}</Text>
            </>
          )}
        </For>

        <For each={m.groups} key={(g) => g.id}>
          {(grp) => (
            <View class="p-1 bg-slate-800">
              <View class="flex flex-row gap-1">
                <Text>{grp.title}</Text>
                <View debugName="grp-add" onPress={() => pushGroupMember(grp)}><Text>+</Text></View>
                <View debugName="grp-pop" onPress={() => popGroupMember(grp)}><Text>-</Text></View>
              </View>
              <For each={grp.members} key={(mb) => mb.code}>
                {(mb) => (
                  <View debugName="member-row" onPress={() => toggleItem(mb)}>
                    <Text>{`${mb.code}:${mb.val}:${mb.active ? "Y" : "N"}`}</Text>
                  </View>
                )}
              </For>
            </View>
          )}
        </For>

        <Index each={m.nums}>
          {(val, i) => <Text>{`n[${i}]=${val}`}</Text>}
        </Index>

        <Index each={waveBuf}>
          {(val, i) => <View style={{ height: val }}><Text>{`w${i}:${val}`}</Text></View>}
        </Index>
      </Show>
    </View>
  );
}

export default defineApp({ init, view: App });
"#;

    let mut dp = DiffPair::build_and_mount(src, true, HostEncoding::Direct);
    // Filter + press filtered row (visual pos != origIdx!) + string-keyed mutations
    dp.press("btn-filter"); // "active"
    assert!(dp.press_nth("str-row", 0)); // flips active -> item leaves "active" filter immediately!
    dp.press("btn-filter"); // "done"
    assert!(dp.press_nth("str-row", 0));
    dp.press("btn-filter"); // "all"
    for btn in [
        "btn-unshift",
        "btn-swap",
        "btn-move",
        "btn-splice",
        "btn-sel-k3",
        "btn-shift",
        "btn-clear",
        "btn-refill",
        "btn-swap",
    ] {
        dp.press(btn);
    }
    // Nested 2D `<For>` mutations + outer group swap
    assert!(dp.press_nth("grp-add", 0));
    assert!(dp.press_nth("member-row", 0));
    dp.press("btn-gswap");
    assert!(dp.press_nth("grp-pop", 1));
    assert!(dp.press_nth("member-row", 0));
    // `<Index>` model array grow/shrink + `buffer(Float32Array)` mutations
    for _ in 0..4 {
        dp.press("btn-nums");
    }
    // Unmount ALL lists (`showLists = false`) and remount (`showLists = true`) -> exact restoration!
    let pre_hide_cs = dp.opt.checksum();
    let pre_hide_live = dp.opt.live_nodes();
    dp.press("btn-lists");
    dp.press("btn-lists");
    assert_eq!(dp.opt.checksum(), pre_hide_cs);
    assert_eq!(dp.opt.live_nodes(), pre_hide_live);
}

// ============================================================================
// Adversarial Matrix 2: 5 Adjacent Dynamic Regions (Anchor Ordering),
// Nested Tail `<Show>`, Logical-AND Fragment, Chained Multi-Child Ternary
// ============================================================================

#[test]
fn adversarial_matrix_2_adjacent_regions_anchors_and_nested_tail_order() {
    let src = r#"
import {
  defineApp, tx, View, Text, Show, Switch, Match, For,
  type Draft, type Focus,
} from "perceus-ui";

interface Entry { id: number; name: string; }
interface Model {
  a: boolean;
  b: boolean;
  c: boolean;
  d: boolean;
  sw: number;
  tern: number;
  andFlag: boolean;
  xs: Entry[];
  nextId: number;
}

function init(): Model {
  return {
    a: false,
    b: false,
    c: false,
    d: false,
    sw: 0,
    tern: 3,
    andFlag: false,
    xs: [],
    nextId: 1,
  };
}

const togA = tx((m: Draft<Model>) => { m.a = !m.a; });
const togB = tx((m: Draft<Model>) => { m.b = !m.b; });
const togC = tx((m: Draft<Model>) => { m.c = !m.c; });
const togD = tx((m: Draft<Model>) => { m.d = !m.d; });
const togAnd = tx((m: Draft<Model>) => { m.andFlag = !m.andFlag; });
const nextSw = tx((m: Draft<Model>) => { m.sw = (m.sw + 1) % 4; });
const nextTern = tx((m: Draft<Model>) => { m.tern = (m.tern + 1) % 4; });
const addX = tx((m: Draft<Model>) => {
  const id = m.nextId;
  m.xs.push({ id, name: "x" + id });
  m.nextId = id + 1;
});
const swapX = tx((m: Draft<Model>) => {
  if (m.xs.length >= 2) m.xs.swap(0, m.xs.length - 1);
});
const clearX = tx((m: Draft<Model>) => { m.xs.clear(); });

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col p-2 bg-slate-900">
      <View class="flex flex-row gap-1">
        <View debugName="btn-a" onPress={() => togA(m)}><Text>a</Text></View>
        <View debugName="btn-b" onPress={() => togB(m)}><Text>b</Text></View>
        <View debugName="btn-c" onPress={() => togC(m)}><Text>c</Text></View>
        <View debugName="btn-d" onPress={() => togD(m)}><Text>d</Text></View>
        <View debugName="btn-and" onPress={() => togAnd(m)}><Text>and</Text></View>
        <View debugName="btn-sw" onPress={() => nextSw(m)}><Text>sw</Text></View>
        <View debugName="btn-tern" onPress={() => nextTern(m)}><Text>tern</Text></View>
        <View debugName="btn-addx" onPress={() => addX(m)}><Text>+x</Text></View>
        <View debugName="btn-swapx" onPress={() => swapX(m)}><Text>sx</Text></View>
        <View debugName="btn-clrx" onPress={() => clearX(m)}><Text>cx</Text></View>
      </View>

      <View class="flex flex-col" debugName="dynamic-zone">
        <Show when={m.a}>
          <Text>A1</Text>
          <Text>A2</Text>
        </Show>
        <For each={m.xs} key={(x) => x.id}>
          {(x) => (
            <>
              <Text>{`F-${x.name}`}</Text>
              <Text>{`F2-${x.name}`}</Text>
            </>
          )}
        </For>
        <Switch>
          <Match when={m.sw === 1}>
            <Text>SW1a</Text>
            <Text>SW1b</Text>
          </Match>
          <Match when={m.sw === 2}>
            <View><Text>SW2</Text></View>
          </Match>
          <Match when={m.sw === 3}>
            <Text>SW3a</Text>
            <Text>SW3b</Text>
            <Text>SW3c</Text>
          </Match>
        </Switch>
        <Show when={m.b}>
          <Text>B-head</Text>
          <Show when={m.c}>
            <Text>C1</Text>
            <Text>C2</Text>
          </Show>
        </Show>
        <Show when={m.d}>
          <View><Text>D</Text></View>
        </Show>
        {m.andFlag && (
          <>
            <View><Text>AND1</Text></View>
            <Text>AND2</Text>
          </>
        )}
        {m.tern === 0 ? (
          <>
            <Text>T0a</Text>
            <Text>T0b</Text>
          </>
        ) : m.tern === 1 ? (
          <>
            <View><Text>T1a</Text></View>
            <Text>T1b</Text>
          </>
        ) : m.tern === 2 ? (
          <Text>T2</Text>
        ) : null}
      </View>
    </View>
  );
}

export default defineApp({ init, view: App });
"#;

    let mut dp = DiffPair::build_and_mount(src, true, HostEncoding::Direct);
    let empty_zone_cs = dp.opt.checksum();
    let empty_zone_live = dp.opt.live_nodes();

    // Mount regions in REVERSE lexical order (tests every negative sibling region anchor!)
    for btn in [
        "btn-tern", // 0 (T0a, T0b)
        "btn-and",  // AND1, AND2
        "btn-d",    // D
        "btn-b",    // B-head (c still false!)
        "btn-c",    // C1, C2 inserted AFTER B-head and BEFORE D!
        "btn-sw",   // SW1a, SW1b
        "btn-addx", // F-x1, F2-x1
        "btn-addx", // F-x2, F2-x2
        "btn-a",    // A1, A2 at the very front!
        "btn-swapx",
        "btn-sw",   // SW2
        "btn-tern", // T1a, T1b
        "btn-sw",   // SW3a, SW3b, SW3c
        "btn-tern", // T2
    ] {
        dp.press(btn);
    }

    // Turn EVERYTHING back OFF -> must restore EXACT initial empty checksum & live node count!
    for btn in [
        "btn-a", "btn-clrx", "btn-sw", // sw=0
        "btn-c", "btn-b", "btn-d", "btn-and", "btn-tern", // tern=3 (null)
    ] {
        dp.press(btn);
    }
    assert_eq!(
        dp.opt.checksum(),
        empty_zone_cs,
        "clearing all 7 adjacent dynamic regions must restore exact empty checksum!\nOPT:\n{}\nREF:\n{}",
        dp.opt.dump(),
        dp.ref_.dump()
    );
    assert_eq!(
        dp.opt.live_nodes(),
        empty_zone_live,
        "clearing all 7 adjacent dynamic regions must leak zero nodes!"
    );
}

// ============================================================================
// Adversarial Matrix 3: Multi-Return Components, Named Slots, Destructured
// Props + Defaults, `props.style` Forwarding, and `local(...)` Lifetimes
// ============================================================================

#[test]
fn adversarial_matrix_3_multireturn_slots_destructuring_and_local_lifetimes() {
    let src = r##"
import {
  defineApp, tx, local, View, Text, Show, Switch, Match, For,
  type Draft, type Focus, type Slot, type StyleProps,
} from "perceus-ui";

interface CardItem { id: number; name: string; }
interface Model {
  mounted: boolean;
  kind: number;
  tab: number;
  cards: CardItem[];
}

function init(): Model {
  return {
    mounted: true,
    kind: 0,
    tab: 0,
    cards: [
      { id: 1, name: "alpha" },
      { id: 2, name: "beta" },
    ],
  };
}

const togMounted = tx((d: Draft<Model>) => { d.mounted = !d.mounted; });
const nextKind = tx((d: Draft<Model>) => { d.kind = (d.kind + 1) % 3; });
const nextTab = tx((d: Draft<Model>) => { d.tab = (d.tab + 1) % 2; });
const swapCards = tx((d: Draft<Model>) => { d.cards.swap(0, 1); });

function MultiRet(props: { kind: number }) {
  if (props.kind === 0) {
    return (
      <>
        <View class="p-1 bg-cyan-800"><Text>MR-0a</Text></View>
        <Text class="text-xs text-cyan-200">MR-0b</Text>
      </>
    );
  }
  if (props.kind === 1) {
    return <View class="p-1 bg-purple-800"><Text>MR-1</Text></View>;
  }
  return <Text class="text-xs text-slate-400">MR-2</Text>;
}

function Chip({
  label,
  tone = "default",
  style,
}: {
  label: string;
  tone?: "default" | "accent";
  style?: StyleProps;
}) {
  return (
    <View
      class={tone === "accent" ? "p-1 bg-emerald-700" : "p-1 bg-slate-700"}
      style={style}
    >
      <Text class="text-xs text-white">{`${tone}:${label}`}</Text>
    </View>
  );
}

function SlottedFrame(props: {
  header: Slot;
  footer?: Slot;
  title: string;
  children: Slot<[string]>;
}) {
  return (
    <View class="flex flex-col p-1 bg-slate-800">
      <View class="p-1">{props.header}</View>
      <View class="p-1">{props.children(props.title)}</View>
      <Show when={props.footer !== undefined}>
        <View class="p-1">{props.footer}</View>
      </Show>
    </View>
  );
}

function StatefulBox(props: { tag: string; btnName: string }) {
  const ui = local({ clicks: 0, open: false, note: "hi" });
  return (
    <View
      debugName={props.btnName}
      class={ui.open ? "p-1 bg-emerald-700" : "p-1 bg-slate-700"}
      onPress={() => {
        ui.clicks = ui.clicks + 1;
        ui.open = !ui.open;
        ui.note = props.tag + "#" + ui.clicks;
      }}
    >
      <Text>{`${props.tag}:${ui.clicks}:${ui.open ? "O" : "C"}:${ui.note}`}</Text>
    </View>
  );
}

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col p-2 gap-1 bg-slate-900">
      <View class="flex flex-row gap-1">
        <View debugName="btn-mount" onPress={() => togMounted(m)}><Text>mnt</Text></View>
        <View debugName="btn-kind" onPress={() => nextKind(m)}><Text>knd</Text></View>
        <View debugName="btn-tab" onPress={() => nextTab(m)}><Text>tab</Text></View>
        <View debugName="btn-swap" onPress={() => swapCards(m)}><Text>swp</Text></View>
      </View>

      <Show when={m.mounted}>
        <MultiRet kind={m.kind} />
        <Chip label="def" />
        <Chip label="acc" tone="accent" style={{ originX: -0.5, opacity: 0.75 }} />

        <SlottedFrame
          title={`K${m.kind}`}
          header={<><Text>H1</Text><Text>H2</Text></>}
          footer={<Text>F-end</Text>}
        >
          {(t) => (
            <>
              <Text>{`body-${t}`}</Text>
              <Text>body-2</Text>
            </>
          )}
        </SlottedFrame>

        <Switch keepAlive>
          <Match when={m.tab === 0}>
            <StatefulBox tag="t0" btnName="box-t0" />
            <Text>tab0-extra</Text>
          </Match>
          <Match when={m.tab === 1}>
            <StatefulBox tag="t1" btnName="box-t1" />
          </Match>
        </Switch>

        <For each={m.cards} key={(c) => c.id}>
          {(c) => <StatefulBox tag={c.name} btnName="card-box" />}
        </For>
      </Show>
    </View>
  );
}

export default defineApp({ init, view: App });
"##;

    let mut dp = DiffPair::build_and_mount(src, true, HostEncoding::Direct);
    // Cycle multi-return component 0 -> 1 -> 2 -> 0
    for _ in 0..3 {
        dp.press("btn-kind");
    }
    // Mutate `local(...)` inside keepAlive tab 0, switch to tab 1, mutate tab 1, switch back -> tab 0 local state MUST survive!
    assert!(dp.press("box-t0"));
    assert!(dp.press("box-t0"));
    assert!(dp.opt.visible_text().contains("t0:2:C:t0#2"));
    dp.press("btn-tab"); // tab 1
    assert!(dp.press("box-t1"));
    assert!(dp.opt.visible_text().contains("t1:1:O:t1#1"));
    dp.press("btn-tab"); // back to tab 0
    assert!(
        dp.opt.visible_text().contains("t0:2:C:t0#2"),
        "keepAlive tab 0 must preserve local(...) state across hide/show!"
    );

    // Mutate `local(...)` inside `<For>` row 0, then swap rows -> local state must travel with keyed row!
    assert!(dp.press_nth("card-box", 0));
    assert!(dp.opt.visible_text().contains("alpha:1:O:alpha#1"));
    dp.press("btn-swap");
    assert!(dp.opt.visible_text().contains("alpha:1:O:alpha#1"));

    // Truly unmount everything (`mounted = false`) and remount (`mounted = true`) -> local state MUST reset to 0 & zero leaks!
    dp.press("btn-mount");
    assert_eq!(dp.opt.detached_nodes(), 0);
    dp.press("btn-mount");
    assert!(
        dp.opt.visible_text().contains("t0:0:C:hi"),
        "remounting after real unmount must reset local(...) state!"
    );
}

// ============================================================================
// Adversarial Matrix 4: <Defer>, <Scroll>, <TextInput>, <FocusRegion>,
// Rich <Text>, Dynamic <Image>, Subscriptions, `update(...)`, Sub-Tx & Copy-Fallback
// ============================================================================

#[test]
fn adversarial_matrix_4_defer_scroll_textinput_focus_rich_text_and_subs() {
    let src = r#"
import {
  defineApp, tx, update,
  View, Text, Image, Show, Defer, Scroll, TextInput,
  type Draft, type Focus, type Sub,
} from "perceus-ui";
import { FocusScope } from "perceus-ui/kit";

interface Model {
  showWidgets: boolean;
  showDefer: boolean;
  flag: boolean;
  n: number;
  ticks: number;
  afterHits: number;
  btnHits: number;
  tag: string;
}

function init(): Model {
  return {
    showWidgets: true,
    showDefer: true,
    flag: true,
    n: 1,
    ticks: 0,
    afterHits: 0,
    btnHits: 0,
    tag: "hello",
  };
}

const subBump = tx((d: Draft<Model>, delta: number) => {
  d.n = d.n + delta;
});
const composedBump = tx((d: Draft<Model>) => {
  subBump(d, 2);
  d.flag = !d.flag;
});
const togWidgets = tx((d: Draft<Model>) => { d.showWidgets = !d.showWidgets; });
const togDefer = tx((d: Draft<Model>) => { d.showDefer = !d.showDefer; });
const onTimerTick = tx((d: Draft<Model>) => { d.ticks = d.ticks + 1; });
const onAfterDone = tx((d: Draft<Model>) => { d.afterHits = d.afterHits + 1; });
const onKey = tx((d: Draft<Model>, delta: number) => { d.btnHits = d.btnHits + delta; });
const setTag = tx((d: Draft<Model>, next: string) => { d.tag = next; });

function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.every(50, () => onTimerTick(m));
  if (m.flag) {
    sub.after(30, () => onAfterDone(m), { restartOn: m.n });
    sub.button("A", () => onKey(m, 1));
    sub.button("B", () => onKey(m, 10));
  } else {
    sub.button("A", () => onKey(m, 100));
  }
}

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col p-2 gap-1 bg-slate-900">
      <View class="flex flex-row gap-1">
        <View debugName="btn-comp" onPress={() => composedBump(m)}><Text>cmp</Text></View>
        <View debugName="btn-upd" onPress={() => update(m, (d) => { d.n = d.n + 5; d.tag = "upd-" + d.n; })}><Text>upd</Text></View>
        <View debugName="btn-wid" onPress={() => togWidgets(m)}><Text>wid</Text></View>
        <View debugName="btn-def" onPress={() => togDefer(m)}><Text>def</Text></View>
      </View>

      <Text debugName="rich-text">
        prefix {m.flag ? "Y" : "N"} {m.n} {null} {false} <Text>{`in-${m.tag}`}</Text>
      </Text>
      <Image src={m.flag ? "icons/a.png" : "icons/b.png"} width={32} height={32} />

      <Show when={m.showDefer}>
        <Defer
          delayFrames={2}
          fallback={
            <>
              <Text>loading-1</Text>
              <Text>loading-2</Text>
            </>
          }
        >
          <View class="p-1 bg-slate-800"><Text>{`ready-${m.n}`}</Text></View>
          <Text>ready-2</Text>
        </Defer>
      </Show>

      <Show when={m.showWidgets}>
        <FocusScope trap>
          <Scroll contentHeight={400} viewportHeight={120}>
            <Text>{`scroll-${m.ticks}-${m.afterHits}-${m.btnHits}`}</Text>
            <TextInput value={m.tag} placeholder="enter" onInput={(v) => setTag(m, v)} />
          </Scroll>
        </FocusScope>
      </Show>
    </View>
  );
}

export default defineApp({ init, view: App, subscriptions });
"#;

    let mut dp = DiffPair::build_and_mount(src, false, HostEncoding::Direct);
    // Advance 4 ticks so `<Defer frames={2}>`, `sub.after(30ms)`, and `sub.every(50ms)` fire!
    for i in 0..4 {
        dp.tick(0, &format!("defer-and-timers-{i}"));
    }
    assert!(dp.opt.visible_text().contains("ready-1"));

    // Fire buttons A+B (verify declaration order + restartOn + sub-tx + inline `update(...)`)
    dp.tick(0x0100 | 0x0200, "chord-AB-down");
    dp.tick(0, "chord-AB-up");
    dp.press("btn-comp"); // flips flag -> changes button subscriptions & Image src!
    dp.tick(0x0100, "btn-A-flag-false-down");
    dp.tick(0, "btn-A-flag-false-up");
    dp.press("btn-upd");

    // Unmount `<Defer>`, remount it, then unmount it at frame 1 BEFORE it finishes!
    dp.press("btn-def"); // off
    dp.press("btn-def"); // on (shows fallback loading-1/loading-2)
    dp.tick(0, "defer-mid-tick");
    dp.press("btn-def"); // cancel before completion!
    dp.tick(0, "after-defer-cancel-1");
    dp.tick(0, "after-defer-cancel-2");

    // Unmount & remount `<FocusScope trap>` + `<Scroll>` + `<TextInput>` -> exact zero leaks!
    // (Note: `sub.every(50)` continues ticking `m.ticks`, so checksum updates deterministically
    // and is verified by `assert_sync`, while `live_nodes()` must return to exact baseline.)
    assert!(dp.opt.visible_text().contains("in-upd-8"));
    let pre_wid_live = dp.opt.live_nodes();
    dp.press("btn-wid");
    dp.press("btn-wid");
    assert_eq!(dp.opt.live_nodes(), pre_wid_live);
}

// ============================================================================
// True Recursive Random AST Grammar Fuzzer (60 Diverse Random Apps!)
// ============================================================================

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn range(&mut self, n: usize) -> usize {
        if n <= 1 {
            0
        } else {
            (self.next_u64() as usize) % n
        }
    }
    fn flip(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }
}

struct FuzzGen {
    rng: Rng,
    next_btn: usize,
    button_names: Vec<String>,
    has_portal: bool,
    has_str_for: bool,
    has_num_for: bool,
}

impl FuzzGen {
    fn new(seed: u64) -> Self {
        Self {
            rng: Rng::new(seed),
            next_btn: 0,
            button_names: Vec::new(),
            has_portal: false,
            has_str_for: false,
            has_num_for: false,
        }
    }

    fn rand_cond(&mut self) -> &'static str {
        const CONDS: &[&str] = &[
            "m.b0",
            "m.b1",
            "!m.b0",
            "m.n > 0",
            "(m.n % 2) === 0",
            "m.mode === 0",
            "m.mode === 1",
            "m.mode !== 2",
            "m.items.length > 0",
            "m.items.length >= 2",
        ];
        CONDS[self.rng.range(CONDS.len())]
    }

    fn rand_class(&mut self) -> String {
        match self.rng.range(4) {
            0 => "\"p-1 bg-slate-800\"".to_owned(),
            1 => format!(
                "cx(\"flex p-1\", {} ? \"bg-emerald-700\" : \"bg-slate-700\")",
                self.rand_cond()
            ),
            2 => format!(
                "`p-1 ${{{} ? \"bg-cyan-700\" : \"bg-indigo-700\"}}`",
                self.rand_cond()
            ),
            _ => format!(
                "{} ? \"p-1 bg-amber-700\" : {} ? \"p-1 bg-purple-700\" : \"p-1 bg-slate-800\"",
                self.rand_cond(),
                self.rand_cond()
            ),
        }
    }

    fn rand_style(&mut self) -> String {
        match self.rng.range(4) {
            0 => String::new(),
            1 => " style={{ opacity: m.b0 ? 1 : 0.5, translateX: m.n * 2 }}".to_owned(),
            2 => " style={{ originX: -0.5, originY: 0.5, rotate: m.n * 15 }}".to_owned(),
            _ => " style={{ skewX: m.b1 ? 6 : 0, arcStart: 0, arcSweep: m.n * 10, arcWidth: 3 }}"
                .to_owned(),
        }
    }

    fn rand_action(&mut self) -> &'static str {
        const ACTIONS: &[&str] = &[
            "() => flipB0(m)",
            "() => flipB1(m)",
            "() => bumpN(m)",
            "() => nextMode(m)",
            "() => addItem(m)",
            "() => popItem(m)",
            "() => swapItems(m)",
            "() => flipFirstItem(m)",
            "() => unshiftItem(m)",
        ];
        ACTIONS[self.rng.range(ACTIONS.len())]
    }

    fn gen_leaf(&mut self) -> String {
        match self.rng.range(4) {
            0 => "<Text class=\"text-xs text-white\">{`n=${m.n} m=${m.mode}`}</Text>".to_string(),
            1 => {
                let id = self.next_btn;
                self.next_btn += 1;
                let name = format!("fb-{id}");
                self.button_names.push(name.clone());
                let act = self.rand_action();
                let cls = self.rand_class();
                let sty = self.rand_style();
                format!(
                    "<View debugName=\"{name}\" class={{{cls}}}{sty} onPress={{{act}}}><Text>{name}</Text></View>"
                )
            }
            2 => "<MiniFrag flag={m.b0} n={m.n} />".to_owned(),
            _ => "<MultiRetComp mode={m.mode} />".to_owned(),
        }
    }

    fn gen_children(&mut self, depth: usize, min_n: usize, max_n: usize) -> String {
        let count = min_n + self.rng.range(max_n - min_n + 1);
        let mut out = String::new();
        for _ in 0..count {
            out.push_str(&self.gen_node(depth));
            out.push('\n');
        }
        out
    }

    fn gen_node(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.gen_leaf();
        }
        match self.rng.range(11) {
            // 0. Multi-child `<Show>` (with/without fallback, with/without keepAlive)
            0 | 1 => {
                let cond = self.rand_cond();
                let ka = if self.rng.flip() { " keepAlive" } else { "" };
                let fb = match self.rng.range(3) {
                    0 => String::new(),
                    1 => format!(" fallback={{{}}}", self.gen_leaf()),
                    _ => format!(" fallback={{<>{}{}</>}}", self.gen_leaf(), self.gen_leaf()),
                };
                let body = self.gen_children(depth - 1, 1, 3);
                format!("<Show when={{{cond}}}{ka}{fb}>\n{body}</Show>")
            }
            // 1. Multi-child `<Switch>` / `<Match>`
            2 => {
                let ka = if self.rng.flip() { " keepAlive" } else { "" };
                let fb = if self.rng.flip() {
                    format!(" fallback={{<>{}{}</>}}", self.gen_leaf(), self.gen_leaf())
                } else {
                    String::new()
                };
                let b0 = self.gen_children(depth - 1, 1, 3);
                let b1 = self.gen_children(depth - 1, 1, 2);
                format!(
                    "<Switch{ka}{fb}>\n<Match when={{m.mode === 0}}>\n{b0}</Match>\n<Match when={{m.mode === 1}}>\n{b1}</Match>\n</Switch>"
                )
            }
            // 2. Fragment `<>...</>`
            3 => {
                let body = self.gen_children(depth - 1, 2, 3);
                format!("<>\n{body}</>")
            }
            // 3. Container `<View>` with multiple dynamic children
            4 => {
                let cls = self.rand_class();
                let sty = self.rand_style();
                let body = self.gen_children(depth - 1, 1, 3);
                format!("<View class={{{cls}}}{sty}>\n{body}</View>")
            }
            // 4. Chained JSX ternary `{c0 ? <...> : c1 ? <...> : <... | null>}`
            5 => {
                let a0 = if self.rng.flip() {
                    format!("<>{}{}</>", self.gen_leaf(), self.gen_leaf())
                } else {
                    let sub = self.gen_node(depth - 1);
                    if sub.trim_start().starts_with('{') {
                        format!("<>{sub}</>")
                    } else {
                        sub
                    }
                };
                let a1 = self.gen_leaf();
                let a2 = if self.rng.flip() {
                    "null".to_owned()
                } else {
                    self.gen_leaf()
                };
                format!("{{m.mode === 0 ? ({a0}) : m.mode === 1 ? ({a1}) : ({a2})}}")
            }
            // 5. Logical-AND `{cond && <...>}`
            6 => {
                let cond = self.rand_cond();
                let rhs = if self.rng.flip() {
                    format!("<>{}{}</>", self.gen_leaf(), self.gen_leaf())
                } else {
                    self.gen_leaf()
                };
                format!("{{{cond} && ({rhs})}}")
            }
            // 6. `<For>` (numeric OR string key, optional filter, optional multi-root row, optional fallback)
            7 if !self.has_num_for || !self.has_str_for => {
                let use_str = self.rng.flip();
                if use_str {
                    self.has_str_for = true;
                } else {
                    self.has_num_for = true;
                }
                let key_attr = if use_str {
                    "key={(it) => it.code}"
                } else {
                    "key={(it) => it.id}"
                };
                let where_attr = if self.rng.flip() {
                    " where={(it) => !m.b1 || it.on}"
                } else {
                    ""
                };
                let fb_attr = if self.rng.flip() {
                    " fallback={<><Text>f-empty1</Text><Text>f-empty2</Text></>}"
                } else {
                    ""
                };
                let frag_row = self.rng.flip();
                let row = if frag_row {
                    r#"<>
                      <View debugName="f-row" class={`p-1 ${it.on ? "bg-emerald-700" : "bg-slate-700"}`} onPress={() => toggleRow(it)}>
                        <Text>{`${i}:${it.code}:${it.on ? "1" : "0"}`}</Text>
                      </View>
                      <Text>{`t-${it.id}`}</Text>
                    </>"#
                } else {
                    r#"<View debugName="f-row" class={cx("p-1", it.on && "bg-emerald-700")} onPress={() => toggleRow(it)}>
                      <Text>{`${i}:${it.code}:${it.on ? "1" : "0"}`}</Text>
                    </View>"#
                };
                format!(
                    "<For each={{m.items}} {key_attr}{where_attr}{fb_attr}>{{(it, i) => ({row})}}</For>"
                )
            }
            // 7. `<Portal>` inside `<Show>`
            8 if !self.has_portal => {
                self.has_portal = true;
                let cond = self.rand_cond();
                format!(
                    "<Show when={{{cond}}}><Portal><View class=\"p-1 bg-slate-950\"><Text>{{`P:${{m.n}}`}}</Text></View><Text>P2</Text></Portal></Show>"
                )
            }
            // 8. `<Index>` over scalar array
            9 => {
                "<Index each={m.nums}>{(v, i) => <Text>{`idx${i}=${v}`}</Text>}</Index>".to_owned()
            }
            // 9. Leaf fallback
            _ => self.gen_leaf(),
        }
    }

    fn build_program(seed: u64) -> (String, Vec<String>) {
        let mut g = Self::new(seed);
        let init_b0 = g.rng.flip();
        let init_b1 = g.rng.flip();
        let init_mode = g.rng.range(3);
        let init_n = g.rng.range(5) as i32;
        let root_children = g.gen_children(3, 2, 4);

        let src = format!(
            r#"import {{
  defineApp, tx, cx, local, count, find,
  View, Text, Show, Switch, Match, For, Index, Portal,
  type Draft, type Focus,
}} from "perceus-ui";

interface Row {{ id: number; code: string; on: boolean; }}
interface Model {{
  b0: boolean;
  b1: boolean;
  mode: number;
  n: number;
  items: Row[];
  nums: number[];
  nextId: number;
}}

function init(): Model {{
  return {{
    b0: {init_b0},
    b1: {init_b1},
    mode: {init_mode},
    n: {init_n},
    items: [
      {{ id: 1, code: "c1", on: true }},
      {{ id: 2, code: "c2", on: false }},
      {{ id: 3, code: "c3", on: true }},
    ],
    nums: [1, 2],
    nextId: 4,
  }};
}}

const flipB0 = tx((d: Draft<Model>) => {{ d.b0 = !d.b0; }});
const flipB1 = tx((d: Draft<Model>) => {{ d.b1 = !d.b1; }});
const bumpN = tx((d: Draft<Model>) => {{ d.n = (d.n + 1) % 7; d.nums.push(d.n); if (d.nums.length > 4) d.nums.shift(); }});
const nextMode = tx((d: Draft<Model>) => {{ d.mode = (d.mode + 1) % 3; }});
const addItem = tx((d: Draft<Model>) => {{
  const id = d.nextId;
  d.items.push({{ id, code: "c" + id, on: (id % 2) === 0 }});
  d.nextId = id + 1;
}});
const unshiftItem = tx((d: Draft<Model>) => {{
  const id = d.nextId;
  d.items.unshift({{ id, code: "u" + id, on: (id % 2) === 1 }});
  d.nextId = id + 1;
}});
const popItem = tx((d: Draft<Model>) => {{
  if (d.items.length > 0) d.items.pop();
}});
const swapItems = tx((d: Draft<Model>) => {{
  const len = d.items.length;
  if (len >= 2) d.items.swap(0, len - 1);
}});
const flipFirstItem = tx((d: Draft<Model>) => {{
  if (d.items.length > 0) d.items[0]!.on = !d.items[0]!.on;
}});
const toggleRow = tx((r: Draft<Row>) => {{ r.on = !r.on; }});

function MiniFrag(props: {{ flag: boolean; n: number }}) {{
  const st = local({{ k: 0 }});
  return (
    <>
      <View class={{props.flag ? "p-1 bg-teal-700" : "p-1 bg-slate-700"}} onPress={{() => {{ st.k = st.k + 1; }}}}>
        <Text>{{`mf:${{props.n}}:${{st.k}}`}}</Text>
      </View>
      <Text>{{`mf2:${{props.flag ? 1 : 0}}`}}</Text>
    </>
  );
}}

function MultiRetComp(props: {{ mode: number }}) {{
  if (props.mode === 0) {{
    return (
      <>
        <Text>R0a</Text>
        <Text>R0b</Text>
      </>
    );
  }}
  if (props.mode === 1) {{
    return <View class="p-1 bg-slate-800"><Text>R1</Text></View>;
  }}
  return <Text>R2</Text>;
}}

function App(m: Focus<Model>) {{
  const onCnt = count(m.items, (r) => r.on);
  const f1 = find(m.items, (r) => r.id === 1);
  return (
    <View class="flex flex-col p-2 bg-slate-900">
      <View class="flex flex-row gap-1">
        <View debugName="g-b0" onPress={{() => flipB0(m)}}><Text>b0</Text></View>
        <View debugName="g-b1" onPress={{() => flipB1(m)}}><Text>b1</Text></View>
        <View debugName="g-n" onPress={{() => bumpN(m)}}><Text>n</Text></View>
        <View debugName="g-mode" onPress={{() => nextMode(m)}}><Text>m</Text></View>
        <View debugName="g-add" onPress={{() => addItem(m)}}><Text>+</Text></View>
        <View debugName="g-unsh" onPress={{() => unshiftItem(m)}}><Text>u</Text></View>
        <View debugName="g-pop" onPress={{() => popItem(m)}}><Text>-</Text></View>
        <View debugName="g-swap" onPress={{() => swapItems(m)}}><Text>s</Text></View>
      </View>
      <Text>{{`on=${{onCnt}} f1=${{f1?.code ?? "none"}}`}}</Text>
      {root_children}
    </View>
  );
}}

export default defineApp({{ init, view: App }});
"#
        );
        (src, g.button_names)
    }
}

#[test]
fn adversarial_matrix_5_for_row_nested_show_swap_portal_keepalive_switch_ret_and_select() {
    let src = r#"
import {
  defineApp, tx, share, select,
  View, Text, Show, For, Portal,
  type Draft, type Focus, type Shared, type StyleProps,
} from "perceus-ui";

interface Entry {
  id: number;
  name: string;
  score: number;
  expanded: boolean;
}

interface SharedMeta {
  readonly badge: string;
  readonly tags: readonly string[];
}

interface Model {
  mode: number;
  keepPortal: boolean;
  mountAll: boolean;
  items: Entry[];
  meta: Shared<SharedMeta>;
  nextId: number;
}

function init(): Model {
  return {
    mode: 0,
    keepPortal: true,
    mountAll: true,
    items: [
      { id: 1, name: "a", score: 30, expanded: false },
      { id: 2, name: "b", score: 10, expanded: false },
      { id: 3, name: "c", score: 20, expanded: true },
    ],
    meta: share({ badge: "v1", tags: ["x", "y"] }),
    nextId: 4,
  };
}

const nextMode = tx((d: Draft<Model>) => { d.mode = (d.mode + 1) % 4; });
const togPortal = tx((d: Draft<Model>) => { d.keepPortal = !d.keepPortal; });
const togAll = tx((d: Draft<Model>) => { d.mountAll = !d.mountAll; });
const toggleExpanded = tx((e: Draft<Entry>) => {
  e.expanded = !e.expanded;
  e.score = e.score + 5;
});
const swapFirstLast = tx((d: Draft<Model>) => {
  const n = d.items.length;
  if (n >= 2) d.items.swap(0, n - 1);
});
const insertAt1 = tx((d: Draft<Model>) => {
  const id = d.nextId;
  d.items.insert(1, { id, name: "ins-" + id, score: id * 7, expanded: false });
  d.nextId = id + 1;
});
const removeAt0 = tx((d: Draft<Model>) => {
  if (d.items.length > 0) d.items.removeAt(0);
});
const removeExpanded = tx((d: Draft<Model>) => {
  d.items.removeWhere((it) => it.expanded);
});
const truncTo2 = tx((d: Draft<Model>) => {
  d.items.truncate(2);
});
const bumpShared = tx((d: Draft<Model>) => {
  const n = d.nextId;
  d.meta = share({ badge: "v" + n, tags: ["t" + n, "z"] });
  d.nextId = n + 1;
});

function SwitchReturn(props: { mode: number }) {
  switch (props.mode) {
    case 0:
      return (
        <>
          <Text>SW-0a</Text>
          <Text>SW-0b</Text>
        </>
      );
    case 1:
      return <View class="p-1 bg-slate-800"><Text>SW-1</Text></View>;
    case 2:
      return null;
    default:
      return <Text>SW-def</Text>;
  }
}

function LeafBox(props: { label: string; style?: StyleProps }) {
  return (
    <View class="p-1 bg-slate-700" style={props.style}>
      <Text>{props.label}</Text>
    </View>
  );
}

function MidWrap(props: { label: string; style?: StyleProps }) {
  return <LeafBox label={props.label} style={props.style} />;
}

function App(m: Focus<Model>) {
  const highScore = select(m.items, {
    where: (it) => it.score >= 15,
  });
  const topTags = select(m.meta.tags, {
    order: (a, b) => (a < b ? -1 : a > b ? 1 : 0),
  });
  return (
    <View class="flex flex-col p-2 gap-1 bg-slate-900">
      <View class="flex flex-row gap-1">
        <View debugName="btn-mode" onPress={() => nextMode(m)}><Text>m</Text></View>
        <View debugName="btn-kp" onPress={() => togPortal(m)}><Text>kp</Text></View>
        <View debugName="btn-all" onPress={() => togAll(m)}><Text>all</Text></View>
        <View debugName="btn-swp" onPress={() => swapFirstLast(m)}><Text>swp</Text></View>
        <View debugName="btn-ins" onPress={() => insertAt1(m)}><Text>ins</Text></View>
        <View debugName="btn-rem0" onPress={() => removeAt0(m)}><Text>r0</Text></View>
        <View debugName="btn-remw" onPress={() => removeExpanded(m)}><Text>rw</Text></View>
        <View debugName="btn-trunc" onPress={() => truncTo2(m)}><Text>tr</Text></View>
        <View debugName="btn-sh" onPress={() => bumpShared(m)}><Text>sh</Text></View>
      </View>

      <Text>{`badge=${m.meta.badge} tags=${m.meta.tags.length}`}</Text>
      <MidWrap label={`hop-${m.mode}`} style={{ opacity: m.mode === 0 ? 1 : 0.6, originX: -0.5 }} />

      <Show when={m.mountAll}>
        <SwitchReturn mode={m.mode} />

        <Show when={m.keepPortal} keepAlive>
          <View class="p-1 bg-indigo-900"><Text>{`kp-main-${m.mode}`}</Text></View>
          <Portal>
            <View class="p-1 bg-slate-950"><Text>{`kp-ov-${m.mode}`}</Text></View>
            <Text>kp-ov-2</Text>
          </Portal>
        </Show>

        <For each={m.items} key={(it) => it.id}>
          {(it) => (
            <>
              <View
                debugName="exp-row"
                class="p-1 bg-slate-800"
                onPress={() => toggleExpanded(it)}
              >
                <Text>{`${it.id}:${it.name}:${it.score}`}</Text>
              </View>
              <Show when={it.expanded}>
                <Text>{`det-1-${it.name}`}</Text>
                <Text>{`det-2-${it.score}`}</Text>
              </Show>
            </>
          )}
        </For>

        <For each={highScore} key={(it) => it.id}>
          {(it) => <Text>{`top:${it.name}=${it.score}`}</Text>}
        </For>

        <For each={topTags} key={(_t, i) => i}>
          {(t) => <Text>{`tag:${t}`}</Text>}
        </For>
      </Show>
    </View>
  );
}

export default defineApp({ init, view: App });
"#;

    let mut dp = DiffPair::build_and_mount(src, true, HostEncoding::Direct);
    // 1. Cycle switch multi-return (0 -> 1 -> 2(null) -> 3 -> 0)
    for _ in 0..4 {
        dp.press("btn-mode");
    }
    // 2. Toggle `<Show keepAlive>` containing `<Portal>` OFF, mutate while detached, toggle ON!
    dp.press("btn-kp"); // off
    dp.press("btn-mode"); // mutate while detached
    dp.press("btn-kp"); // on -> must re-attach overlay AND sync `kp-ov-1`!
    // 3. Swap `<For>` rows FIRST, THEN expand the moved row's nested `<Show>`!
    dp.press("btn-swp");
    assert!(dp.press_nth("exp-row", 0));
    assert!(dp.press_nth("exp-row", 2));
    // 4. Insert, swap again, removeWhere, removeAt, truncate, bump Shared<T>
    for btn in [
        "btn-ins",
        "btn-swp",
        "btn-remw",
        "btn-ins",
        "btn-rem0",
        "btn-trunc",
        "btn-sh",
    ] {
        dp.press(btn);
    }
    // 5. Unmount everything and remount -> exact zero leaked nodes!
    dp.press("btn-all");
    assert_eq!(dp.opt.detached_nodes(), 0);
    dp.press("btn-all");
}

#[test]
fn adversarial_matrix_6_direct_vs_cmdbuf_and_perceus_on_off_differential() {
    for seed in 0..10u64 {
        let (src, extra_btns) = FuzzGen::build_program(seed + 5000);
        let entry = PathBuf::from("/virtual/app.tsx");
        let mut vfs = BTreeMap::new();
        vfs.insert(entry.clone(), src.clone());

        let mk_opts = |encoding: HostEncoding, perceus: bool| UiBuildOptions {
            check: UiCheckOptions {
                virtual_files: Some(vfs.clone()),
                strict_mode: true,
                ..UiCheckOptions::default()
            },
            host_encoding: encoding,
            perceus_enabled: perceus,
            ..UiBuildOptions::default()
        };

        let oxc_direct_on = build_ui_entry(&entry, &mk_opts(HostEncoding::Direct, true))
            .unwrap_or_else(|e| panic!("seed {seed} direct+perceus build failed: {e:#?}"))
            .oxc_bytes;
        let oxc_cmd_on = build_ui_entry(&entry, &mk_opts(HostEncoding::CommandBuffer, true))
            .unwrap_or_else(|e| panic!("seed {seed} cmdbuf+perceus build failed: {e:#?}"))
            .oxc_bytes;
        let oxc_direct_off = build_ui_entry(&entry, &mk_opts(HostEncoding::Direct, false))
            .unwrap_or_else(|e| panic!("seed {seed} direct+no-perceus build failed: {e:#?}"))
            .oxc_bytes;

        let mut h_don = DiffHost::mount(&oxc_direct_on);
        let mut h_con = DiffHost::mount(&oxc_cmd_on);
        let mut h_doff = DiffHost::mount(&oxc_direct_off);

        assert_eq!(
            h_don.checksum(),
            h_con.checksum(),
            "seed {seed} mount Direct vs CmdBuf"
        );
        assert_eq!(
            h_don.checksum(),
            h_doff.checksum(),
            "seed {seed} mount Perceus ON vs OFF"
        );

        let global_btns = [
            "g-b0", "g-b1", "g-n", "g-mode", "g-add", "g-unsh", "g-pop", "g-swap",
        ];
        let mut rng = Rng::new(seed ^ 0xCAFE_BABE);
        for step in 0..15usize {
            let pick = rng.range(10);
            let label = format!("seed {seed} step {step}");
            if pick < 6 || (pick < 8 && !extra_btns.is_empty()) {
                let b = if pick < 6 {
                    global_btns[rng.range(global_btns.len())]
                } else {
                    &extra_btns[rng.range(extra_btns.len())]
                };
                let found = h_don.press_debug_name(b);
                assert!(found || pick >= 6, "{label}: missing global button {b}");
                assert_eq!(found, h_con.press_debug_name(b), "{label}: CmdBuf {b}");
                assert_eq!(
                    found,
                    h_doff.press_debug_name(b),
                    "{label}: Perceus OFF {b}"
                );
            } else {
                for host in [&mut h_don, &mut h_con, &mut h_doff] {
                    let out = host.run_tick(0);
                    assert!(
                        out.step_error.is_none() && out.view_error.is_none(),
                        "{label}: unexpected idle error: {out:?}"
                    );
                }
            }
            let model = h_don.encode_model();
            assert_eq!(
                model,
                h_con.encode_model(),
                "{label} model Direct vs CmdBuf"
            );
            assert_eq!(
                model,
                h_doff.encode_model(),
                "{label} model Perceus ON vs OFF"
            );
            assert_eq!(
                h_don.checksum(),
                h_con.checksum(),
                "seed {seed} step {step} Direct vs CmdBuf"
            );
            assert_eq!(
                h_don.checksum(),
                h_doff.checksum(),
                "seed {seed} step {step} Perceus ON vs OFF"
            );
            assert_eq!(
                h_don.live_nodes(),
                h_con.live_nodes(),
                "seed {seed} step {step} live_nodes Direct vs CmdBuf"
            );
        }
    }
}

#[test]
fn grammar_fuzzer_100_recursive_random_jsx_apps_differential() {
    let global_btns = [
        "g-b0", "g-b1", "g-n", "g-mode", "g-add", "g-unsh", "g-pop", "g-swap",
    ];
    for seed in 0..100u64 {
        let (src, extra_btns) = FuzzGen::build_program(seed + 1000);
        let encoding = if seed % 5 == 0 {
            HostEncoding::CommandBuffer
        } else {
            HostEncoding::Direct
        };
        let mut dp = DiffPair::build_and_mount(&src, true, encoding);
        let mut rng = Rng::new(seed ^ 0xDEAD_BEEF);

        for step in 0..18usize {
            let pick = rng.range(10);
            if pick < 6 {
                let b = global_btns[rng.range(global_btns.len())];
                assert!(
                    dp.opt.press_debug_name(b),
                    "seed {seed} step {step}: missing {b} in opt"
                );
                assert!(
                    dp.ref_.press_debug_name(b),
                    "seed {seed} step {step}: missing {b} in ref"
                );
                dp.assert_sync(&format!("seed{seed}-step{step}-press({b})\nSRC:\n{src}"));
            } else if pick < 8 && !extra_btns.is_empty() {
                let b = &extra_btns[rng.range(extra_btns.len())];
                let a = dp.opt.press_debug_name(b);
                let r = dp.ref_.press_debug_name(b);
                assert_eq!(
                    a, r,
                    "seed{seed}-step{step}-press({b}) presence mismatch\nSRC:\n{src}"
                );
                dp.assert_sync(&format!("seed{seed}-step{step}-press({b})\nSRC:\n{src}"));
            } else if pick == 8 {
                let nth = rng.range(4);
                let a = dp.opt.press_nth_debug_name("f-row", nth);
                let r = dp.ref_.press_nth_debug_name("f-row", nth);
                assert_eq!(
                    a, r,
                    "seed{seed}-step{step}-press_nth(f-row,{nth}) presence mismatch\nSRC:\n{src}"
                );
                dp.assert_sync(&format!(
                    "seed{seed}-step{step}-press_nth(f-row,{nth})\nSRC:\n{src}"
                ));
            } else {
                dp.tick(0, &format!("seed{seed}-step{step}-idle\nSRC:\n{src}"));
            }
        }
    }
}

/// Matrix 7: Regression & strict-mode differential test for the 5 idiomatic TS/framework
/// patterns surfaced while rewriting `examples/perceus-ui/stopwatch-factory`:
///   1. Split subscriptions across per-page / nested / cross-module helper functions
///      (taking `(m, sub)`, `(slice, sub)`, and swapped `(sub, m)`).
///   2. Transactions called from subscriptions directly on a model slice
///      (`tickClock(m.clock)`, `stepStopwatch(sw, dt)`, `stepTimer(m.timer, m.settings.rate, dt)`).
///   3. `for...of` over draft/model arrays (read + `break`, `continue` + early `return`,
///      in-place element mutation `item.hits += 1`, scalar `number[]` sum, and `for...of` in subs).
///   4. Ternary & short-circuit expressions passed directly as arguments to read-only borrow
///      helpers inside `TreeUniqueInOut` transactions (`recordKey(m, delta < 0 ? "A" : "B", ...)`).
///   5. Union types built from another type alias (`type PageId = "launcher" | AppId`,
///      `type MaybePageId = PageId | null`, `type FullMode = BaseMode | "paused"`), used both
///      in `Model` fields and as flat scalar `tx` parameters.
#[test]
fn adversarial_matrix_7_split_subs_slice_tx_for_of_ternary_args_and_union_aliases() {
    let model_ts = r#"
import { tx, type Draft, type Focus } from "perceus-ui";

export type Key = "A" | "B";
export type AppId = "stopwatch" | "alarm" | "timer";
export type PageId = "launcher" | AppId;
export type MaybePageId = PageId | null;
export type BaseMode = "idle" | "running";
export type FullMode = BaseMode | "paused";

export interface ClockSlice {
  ticks: number;
  hour: number;
  minute: number;
}

export interface StopwatchSlice {
  status: FullMode;
  elapsedMs: number;
  toggles: number;
}

export interface AlarmItem {
  id: number;
  hour: number;
  minute: number;
  enabled: boolean;
  hits: number;
}

export interface AlarmSlice {
  items: AlarmItem[];
  ringingId: number | null;
  checkedCount: number;
}

export interface TimerSlice {
  remainingMs: number;
  running: boolean;
}

export interface SettingsSlice {
  sfx: boolean;
  rate: number;
  label: string;
}

export interface Model {
  page: PageId;
  lastPage: MaybePageId;
  clock: ClockSlice;
  stopwatch: StopwatchSlice;
  alarm: AlarmSlice;
  timer: TimerSlice;
  settings: SettingsSlice;
  scores: number[];
  scoreSum: number;
  lastKeyLog: string;
}

export function init(): Model {
  return {
    page: "launcher",
    lastPage: null,
    clock: { ticks: 0, hour: 7, minute: 30 },
    stopwatch: { status: "idle", elapsedMs: 0, toggles: 0 },
    alarm: {
      items: [
        { id: 1, hour: 6, minute: 0, enabled: false, hits: 0 },
        { id: 2, hour: 7, minute: 30, enabled: true, hits: 0 },
        { id: 3, hour: 8, minute: 15, enabled: true, hits: 0 },
      ],
      ringingId: null,
      checkedCount: 0,
    },
    timer: { remainingMs: 500, running: false },
    settings: { sfx: true, rate: 2, label: "ok" },
    scores: [10, 20, 30],
    scoreSum: 0,
    lastKeyLog: "none",
  };
}

/** Read-only borrow helper taking `Draft<Model>` and scalar args (Bug 4 target). */
export function formatKeyLog(m: Draft<Model>, key: Key, tag: string): string {
  const sfxTag = m.settings.sfx ? "on" : "off";
  return `${key}:${tag}:${sfxTag}:${m.page}`;
}

/** Navigate using union-of-alias parameter `PageId` (Bug 5 target). */
export const navigate = tx((m: Draft<Model>, target: PageId) => {
  m.lastPage = m.page;
  m.page = target;
});

/** Direct ternary & short-circuit args passed to a borrow helper (Bug 4 target). */
export const cycleWithTernary = tx((m: Draft<Model>, delta: number) => {
  const msg = formatKeyLog(
    m,
    delta < 0 ? "A" : "B",
    m.page === "launcher" ? "home" : m.settings.label || "app",
  );
  m.lastKeyLog = msg;
  m.settings.sfx = !m.settings.sfx;
});

/** `for...of` over draft struct array with `break`, `continue`, element mutation & scalar array (Bug 3 target). */
export const scanAndBumpAlarms = tx((m: Draft<Model>) => {
  // 1. Read + break (stopwatch-factory/system.ts pattern)
  let matched: number | null = null;
  for (const alarm of m.alarm.items) {
    if (!alarm.enabled) continue;
    if (alarm.hour === m.clock.hour && alarm.minute === m.clock.minute) {
      matched = alarm.id;
      break;
    }
  }
  m.alarm.ringingId = matched;

  // 2. Mutate elements through `for...of` loop variable
  for (const item of m.alarm.items) {
    if (!item.enabled) continue;
    item.hits = item.hits + 1;
  }

  // 3. `for...of` over scalar `number[]`
  let total = 0;
  for (const sc of m.scores) {
    total = total + sc;
  }
  m.scoreSum = total;
  m.alarm.checkedCount = m.alarm.checkedCount + 1;
});

/** `for...of` with early `return` inside the loop body (Bug 3 abrupt exit target). */
export const findFirstEnabled = tx((m: Draft<Model>, targetHour: number) => {
  for (const alarm of m.alarm.items) {
    if (alarm.enabled && alarm.hour === targetHour) {
      m.alarm.ringingId = alarm.id;
      return;
    }
  }
  m.alarm.ringingId = null;
});

/** Slice transactions called from subscriptions (Bug 2 targets). */
export const tickClock = tx((c: Draft<ClockSlice>) => {
  c.ticks = c.ticks + 1;
});

export const stepStopwatch = tx((sw: Draft<StopwatchSlice>, dt: number) => {
  sw.elapsedMs = sw.elapsedMs + Math.round(dt);
});

export const toggleStopwatch = tx((sw: Draft<StopwatchSlice>) => {
  sw.toggles = sw.toggles + 1;
  sw.status = sw.status === "running" ? "paused" : "running";
});

export const stepTimer = tx((t: Draft<TimerSlice>, rate: number, dt: number) => {
  const next = t.remainingMs - Math.round(dt) * rate;
  if (next <= 0) {
    t.remainingMs = 0;
    t.running = false;
  } else {
    t.remainingMs = next;
  }
});

export const startTimer = tx((t: Draft<TimerSlice>) => {
  t.running = true;
});
"#;

    let subs_clock_ts = r#"
import type { Focus, Sub } from "perceus-ui";
import { tickClock, scanAndBumpAlarms, type Model } from "./model";

function nestedAlarmSub(m: Focus<Model>, sub: Sub) {
  let hasEnabled = false;
  for (const a of m.alarm.items) {
    if (a.enabled) {
      hasEnabled = true;
      break;
    }
  }
  if (hasEnabled && m.page === "alarm") {
    sub.every(50, () => scanAndBumpAlarms(m), { key: "alarm-poll" });
  }
}

export function clockSubs(m: Focus<Model>, sub: Sub) {
  sub.every(50, () => tickClock(m.clock), { key: "clock-tick" });
  nestedAlarmSub(m, sub);
}
"#;

    let subs_stopwatch_ts = r#"
import type { Focus, Sub } from "perceus-ui";
import { stepStopwatch, toggleStopwatch, type StopwatchSlice } from "./model";

export function stopwatchSubs(sw: Focus<StopwatchSlice>, sub: Sub) {
  sub.button("A", () => toggleStopwatch(sw), { key: "sw-btn-a" });
  if (sw.status === "running") {
    sub.frame((dt) => stepStopwatch(sw, dt), { key: "sw-frame" });
  }
}
"#;

    let subs_alarm_ts = r#"
import type { Focus, Sub } from "perceus-ui";
import { findFirstEnabled, type Model } from "./model";

/** Swapped parameter order `(sub, m)` + scalar pre-capture `m.clock.hour`. */
export function alarmKeySubs(sub: Sub, m: Focus<Model>) {
  sub.button("B", () => findFirstEnabled(m, m.clock.hour), { key: "alarm-btn-b" });
}
"#;

    let app_tsx = r#"
import { defineApp, View, Text, For, type Focus, type Sub } from "perceus-ui";
import {
  init,
  navigate,
  cycleWithTernary,
  scanAndBumpAlarms,
  startTimer,
  stepTimer,
  type Model,
} from "./model";
import { clockSubs } from "./subs_clock";
import { stopwatchSubs } from "./subs_stopwatch";
import { alarmKeySubs } from "./subs_alarm";

function subscriptions(m: Focus<Model>, sub: Sub) {
  clockSubs(m, sub);
  if (m.page === "stopwatch") {
    stopwatchSubs(m.stopwatch, sub);
  }
  if (m.page === "alarm") {
    alarmKeySubs(sub, m);
  }
  if (m.page === "timer" && m.timer.running) {
    sub.frame((dt) => stepTimer(m.timer, m.settings.rate, dt), { key: "timer-frame" });
  }
}

function App(m: Focus<Model>) {
  return (
    <View class="flex-col">
      <Text class="text-xs text-white">
        {`p=${m.page} lp=${m.lastPage ?? "none"} ck=${m.clock.ticks} sw=${m.stopwatch.status}:${m.stopwatch.elapsedMs}:${m.stopwatch.toggles}`}
      </Text>
      <Text class="text-xs text-white">
        {`al=${m.alarm.ringingId ?? -1}:${m.alarm.checkedCount} tm=${m.timer.remainingMs}:${m.timer.running ? 1 : 0} sc=${m.scoreSum} kl=${m.lastKeyLog}`}
      </Text>
      <For each={m.alarm.items} key={(it) => it.id}>
        {(it) => <Text class="text-xs text-white">{`a${it.id}:${it.hits}`}</Text>}
      </For>
      <View debugName="go-sw" onPress={() => navigate(m, "stopwatch")} />
      <View debugName="go-al" onPress={() => navigate(m, "alarm")} />
      <View debugName="go-tm" onPress={() => navigate(m, "timer")} />
      <View debugName="go-home" onPress={() => navigate(m, "launcher")} />
      <View debugName="cyc-neg" onPress={() => cycleWithTernary(m, -1)} />
      <View debugName="cyc-pos" onPress={() => cycleWithTernary(m, 1)} />
      <View debugName="scan-al" onPress={() => scanAndBumpAlarms(m)} />
      <View debugName="start-tm" onPress={() => startTimer(m.timer)} />
    </View>
  );
}

export default defineApp({ init, view: App, subscriptions });
"#;

    let make_vfs = || {
        let mut vfs = BTreeMap::new();
        vfs.insert(PathBuf::from("/virtual/model.ts"), model_ts.to_owned());
        vfs.insert(
            PathBuf::from("/virtual/subs_clock.ts"),
            subs_clock_ts.to_owned(),
        );
        vfs.insert(
            PathBuf::from("/virtual/subs_stopwatch.ts"),
            subs_stopwatch_ts.to_owned(),
        );
        vfs.insert(
            PathBuf::from("/virtual/subs_alarm.ts"),
            subs_alarm_ts.to_owned(),
        );
        vfs.insert(PathBuf::from("/virtual/app.tsx"), app_tsx.to_owned());
        vfs
    };

    for encoding in [HostEncoding::Direct, HostEncoding::CommandBuffer] {
        // Strict mode = true -> MUST compile with 0 errors and 0 findings!
        let mut dp = DiffPair::build_and_mount_vfs(make_vfs(), true, encoding);

        // 1. Test Bug 4 (ternary & short-circuit args passed to borrow helper)
        dp.press("cyc-neg");
        assert!(
            dp.opt.visible_text().contains("kl=A:home:on:launcher"),
            "expected ternary borrow helper result, got: {}",
            dp.opt.visible_text()
        );
        dp.press("cyc-pos");
        assert!(dp.opt.visible_text().contains("kl=B:home:off:launcher"));

        // 2. Test Bug 3 (`for...of` read+break, element mutation, scalar array)
        dp.press("scan-al");
        let txt = dp.opt.visible_text();
        assert!(txt.contains("al=2:1"), "expected ringingId=2: {txt}");
        assert!(txt.contains("sc=60"), "expected scoreSum=60: {txt}");
        assert!(
            txt.contains("a1:0") && txt.contains("a2:1") && txt.contains("a3:1"),
            "expected enabled items bumped via for...of: {txt}"
        );

        // 3. Test Bug 1 & 2 (split `clockSubs` firing `tickClock(m.clock)` every 50ms)
        for i in 0..4 {
            dp.tick(0, &format!("clock-every-{encoding:?}-{i}"));
        }
        assert!(
            !dp.opt.visible_text().contains("ck=0"),
            "expected split clockSubs to tick m.clock: {}",
            dp.opt.visible_text()
        );

        // 4. Test Bug 5 (`navigate(m, "stopwatch")` union alias) + Bug 1 & 2 (slice helper `stopwatchSubs(m.stopwatch, sub)`)
        dp.press("go-sw");
        assert!(dp.opt.visible_text().contains("p=stopwatch lp=launcher"));
        // Press physical button A (`0x0100`) -> triggers `toggleStopwatch(sw)` inside `stopwatchSubs`!
        dp.tick(0x0100, "sw-btn-a-down");
        dp.tick(0, "sw-btn-a-up");
        assert!(
            dp.opt.visible_text().contains("sw=running:"),
            "expected stopwatchSubs button A to start stopwatch: {}",
            dp.opt.visible_text()
        );
        // Advance 3 frames -> triggers `sub.frame((dt) => stepStopwatch(sw, dt))`!
        for i in 0..3 {
            dp.tick(0, &format!("sw-frame-{encoding:?}-{i}"));
        }
        assert!(
            !dp.opt.visible_text().contains("sw=running:0:"),
            "expected stepStopwatch(sw, dt) to advance elapsedMs: {}",
            dp.opt.visible_text()
        );
        // Ternary borrow helper on non-launcher page (`m.settings.label || "app"`)
        dp.press("cyc-neg");
        assert!(dp.opt.visible_text().contains("kl=A:ok:on:stopwatch"));

        // 5. Switch to alarm page -> tests swapped `(sub, m)` helper + `for...of` early return + nested sub helper
        dp.press("go-al");
        dp.tick(0x0200, "alarm-btn-b-down");
        dp.tick(0, "alarm-btn-b-up");
        for i in 0..4 {
            dp.tick(0, &format!("alarm-poll-{encoding:?}-{i}"));
        }
        assert!(
            !dp.opt.visible_text().contains("a2:1"),
            "expected nestedAlarmSub to fire scanAndBumpAlarms: {}",
            dp.opt.visible_text()
        );

        // 6. Switch to timer page -> inline slice tx with pre-captured scalar `stepTimer(m.timer, m.settings.rate, dt)`
        dp.press("go-tm");
        dp.press("start-tm");
        for i in 0..3 {
            dp.tick(0, &format!("timer-frame-{encoding:?}-{i}"));
        }
        assert!(
            !dp.opt.visible_text().contains("tm=500:"),
            "expected stepTimer(m.timer, m.settings.rate, dt) to decrement remainingMs: {}",
            dp.opt.visible_text()
        );

        // 7. Return home -> zero leaks & exact sync
        dp.press("go-home");
        dp.tick(0, "home-idle");
    }
}
