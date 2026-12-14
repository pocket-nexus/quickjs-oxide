#![cfg(feature = "ui")]
//! Test Layer 10: Replacing a running application underneath its live state
//! (`docs/perceus-ui/design.md` `D22`, `docs/perceus-ui/implementation.md` §13,
//! `docs/perceus-ui/quality-and-tooling.md` §5 Layer 10).
//!
//! Covers:
//! 1. Same-image live replacement at an arbitrary mid-run frame — preserving Model + numeric
//!    workspace (`buffer(...)`), discarding local transient state and pending timers, and
//!    producing a scene checksum bit-for-bit equal to a fresh instance mounted from the same state.
//! 2. Changed-image replacement with identical structure hash (UI presentation changed underneath
//!    live state).
//! 3. Changed-image replacement with schema migration (`migrate(oldVersion, data)`).
//! 4. Changed-image replacement with changed schema and no `migrate` (`FallbackInitNoMigrate`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use quickjs_oxide::engine::api::ui::{
    UiBuildOptions, UiCheckOptions, build_ui_entry, replace_running_app, ui_host,
};

fn build_virtual_strict(source: &str) -> Vec<u8> {
    let entry = PathBuf::from("/virtual/d22_app.tsx");
    let mut vfs = BTreeMap::new();
    vfs.insert(entry.clone(), source.to_owned());
    let opts = UiBuildOptions {
        check: UiCheckOptions {
            virtual_files: Some(vfs),
            strict_mode: true,
            ..UiCheckOptions::default()
        },
        ..UiBuildOptions::default()
    };
    build_ui_entry(&entry, &opts)
        .unwrap_or_else(|diags| panic!("strict build failed: {diags:#?}"))
        .oxc_bytes
}

fn boot_driver(
    oxc: &[u8],
) -> (
    oxide_core::Runtime,
    ui_host::LinearAppDriver<ui_host::TreeUiHost>,
) {
    let mut rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let host = ui_host::TreeUiHost::with_viewport(466, 466);
    let mut drv = ui_host::LinearAppDriver::with_config(host, (466, 466), 60);
    drv.install(&mut rt).unwrap();
    rt.run_image(oxc).unwrap().unwrap();
    rt.run_jobs().unwrap();
    drv.mount(&mut rt).unwrap();
    (rt, drv)
}

#[test]
fn layer10_replace_same_image_preserves_model_and_workspaces_and_discards_local_transients() {
    let src = r#"import { defineApp, tx, local, buffer, Index, type Draft, type Focus, type Sub } from "perceus-ui";

export const bins = buffer(Float32Array, 4);

interface Model {
  count: number;
  running: boolean;
}

function init(): Model {
  return { count: 0, running: false };
}

const bump = tx((m: Draft<Model>) => {
  m.count += 1;
  bins[0] = m.count * 10;
  bins[1] = m.count * 20;
});

const toggleRun = tx((m: Draft<Model>) => {
  m.running = !m.running;
});

function subscriptions(m: Focus<Model>, sub: Sub) {
  if (m.running) {
    sub.every(50, () => bump(m));
  }
  sub.button("A", () => bump(m), { on: "press" });
  sub.button("B", () => toggleRun(m), { on: "press" });
}

function App(m: Focus<Model>) {
  const ui = local({ expanded: false });
  return (
    <View class="flex flex-col p-4">
      <Text debugName="count-text">{`Count:${m.count}`}</Text>
      <Text debugName="local-text">{ui.expanded ? "OPEN" : "CLOSED"}</Text>
      <View debugName="toggle-local" onPress={() => { ui.expanded = !ui.expanded; }}>
        <Text>Toggle</Text>
      </View>
      <Index each={bins}>
        {(val, i) => <Text debugName={`bin-${i}`}>{`${val}`}</Text>}
      </Index>
    </View>
  );
}

export default defineApp({ init, view: App, subscriptions });
"#;

    let oxc = build_virtual_strict(src);
    let (mut rt, mut drv) = boot_driver(&oxc);

    // Advance several frames: bump model + numeric workspace (`bins[0..2]`), flip local transient `expanded = true`,
    // and start a timer subscription (`running = true`).
    drv.tick(&mut rt, ui_host::TickInput::buttons(1, 0x0100))
        .unwrap(); // A -> count=1, bins[0]=10, bins[1]=20
    drv.tick(&mut rt, ui_host::TickInput::idle(2)).unwrap();
    drv.tick(&mut rt, ui_host::TickInput::buttons(3, 0x0100))
        .unwrap(); // A -> count=2, bins[0]=20, bins[1]=40
    drv.tick(&mut rt, ui_host::TickInput::idle(4)).unwrap();
    drv.tick(&mut rt, ui_host::TickInput::buttons(5, 0x0200))
        .unwrap(); // B -> running=true
    drv.tick(&mut rt, ui_host::TickInput::idle(6)).unwrap();

    // Verify local transient was toggled via press on `toggle-local`
    let toggle_id = drv.backend().find_by_debug_name("toggle-local");
    if let Some(toggle_id) = toggle_id {
        let press = ui_host::TickInput {
            tick: 7,
            buttons: 0,
            touches: vec![
                ui_host::TouchContact {
                    x: 10,
                    y: 10,
                    contact_id: 0,
                    phase: ui_host::TouchPhase::Down,
                    cancelled: false,
                }
                .pack(),
            ],
            hits: vec![toggle_id as i32],
        };
        drv.tick(&mut rt, press).unwrap();
        let release = ui_host::TickInput {
            tick: 8,
            buttons: 0,
            touches: vec![],
            hits: vec![],
        };
        drv.tick(&mut rt, release).unwrap();
    }

    // Replace the running application with the exact same image underneath its live state!
    let (mut rt2, mut drv2, disp, snap) = replace_running_app(rt, drv, &oxc, None).unwrap();
    assert_eq!(disp, ui_host::ReloadDisposition::DecodedSameSchema);
    assert!(
        snap.workspaces_json.is_some(),
        "expected numeric workspace snapshot in replacement capture"
    );

    // Scene must show preserved model (`Count:2`), preserved workspace (`20`, `40`),
    // and DISCARDED local transient (`CLOSED` again)!
    let dump = drv2.backend().debug_dump();
    assert!(
        dump.contains("Count:2"),
        "model count not preserved:\n{dump}"
    );
    assert!(
        dump.contains("CLOSED"),
        "local transient should reset on replace:\n{dump}"
    );
    assert!(
        dump.contains("20"),
        "workspace bin[0] not preserved:\n{dump}"
    );
    assert!(
        dump.contains("40"),
        "workspace bin[1] not preserved:\n{dump}"
    );

    // Compare scene checksum against a completely fresh app mounted directly from the same snapshot!
    let mut fresh_rt = oxide_core::Runtime::new(oxide_core::RuntimeOptions::default()).unwrap();
    let fresh_host = ui_host::TreeUiHost::with_viewport(466, 466);
    let mut fresh_drv = ui_host::LinearAppDriver::with_config(fresh_host, (466, 466), 60);
    fresh_drv.install(&mut fresh_rt).unwrap();
    fresh_rt.run_image(&oxc).unwrap().unwrap();
    fresh_rt.run_jobs().unwrap();
    fresh_drv
        .mount_from_replacement_snapshot(&mut fresh_rt, &snap)
        .unwrap();
    assert_eq!(
        drv2.scene_checksum(),
        fresh_drv.scene_checksum(),
        "replaced scene checksum must match fresh mount from identical snapshot"
    );

    // Subscriptions were reconciled from the preserved model (`running == true`), so advancing
    // past the 50ms timer interval continues incrementing the count!
    drv2.tick(&mut rt2, ui_host::TickInput::idle(15)).unwrap();
    let after_timer = drv2.encode_model(&mut rt2).unwrap();
    assert!(
        !after_timer.contains("\"count\":2"),
        "expected reconciled timer subscription to keep firing after replace, got {after_timer}"
    );

    drv2.teardown(&mut rt2);
    fresh_drv.teardown(&mut fresh_rt);
}

#[test]
fn layer10_replace_changed_image_same_schema_migrated_schema_and_fallback_init() {
    let v1_src = r#"import { defineApp, tx, type Draft, type Focus, type Sub } from "perceus-ui";
interface Model { count: number; }
function init(): Model { return { count: 0 }; }
const inc = tx((m: Draft<Model>) => { m.count += 1; });
function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => inc(m), { on: "press" });
}
function App(m: Focus<Model>) {
  return <View><Text>{`v1:${m.count}`}</Text></View>;
}
export default defineApp({ schema: 1, init, view: App, subscriptions });
"#;

    // v1b: identical schema (same Model), updated UI presentation ("v1b:...")
    let v1b_src = v1_src.replace("v1:${m.count}", "v1b:${m.count}");

    // v2 with migrate: new field `label`, schema: 2
    let v2_migrate_src = r#"import { defineApp, tx, type Draft, type Focus, type Sub } from "perceus-ui";
interface Model { count: number; label: string; }
function init(): Model { return { count: 0, label: "fresh" }; }
const inc = tx((m: Draft<Model>) => { m.count += 1; });
function subscriptions(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => inc(m), { on: "press" });
}
function migrate(_oldVersion: number, data: any): Model {
  return { count: (data.count ?? 0) * 10, label: "migrated" };
}
function App(m: Focus<Model>) {
  return <View><Text>{`v2:${m.label}:${m.count}`}</Text></View>;
}
export default defineApp({ schema: 2, init, view: App, subscriptions, migrate });
"#;

    // v3 without migrate: schema: 3, no migrate -> FallbackInitNoMigrate
    let v3_no_migrate_src = r#"import { defineApp, type Focus } from "perceus-ui";
interface Model { count: number; label: string; extra: boolean; }
function init(): Model { return { count: 99, label: "reinit", extra: true }; }
function App(m: Focus<Model>) {
  return <View><Text>{`v3:${m.label}:${m.count}`}</Text></View>;
}
export default defineApp({ schema: 3, init, view: App });
"#;

    let oxc_v1 = build_virtual_strict(v1_src);
    let oxc_v1b = build_virtual_strict(&v1b_src);
    let oxc_v2 = build_virtual_strict(v2_migrate_src);
    let oxc_v3 = build_virtual_strict(v3_no_migrate_src);

    // Boot v1 and increment count to 3
    let (mut rt, mut drv) = boot_driver(&oxc_v1);
    for tick in [1u64, 3, 5] {
        drv.tick(&mut rt, ui_host::TickInput::buttons(tick, 0x0100))
            .unwrap();
        drv.tick(&mut rt, ui_host::TickInput::idle(tick + 1))
            .unwrap();
    }
    assert!(drv.backend().debug_dump().contains("v1:3"));

    // 1. Replace v1 -> v1b (same schema, new view code)
    let (rt, drv, disp1, _) = replace_running_app(rt, drv, &oxc_v1b, None).unwrap();
    assert_eq!(disp1, ui_host::ReloadDisposition::DecodedSameSchema);
    assert!(drv.backend().debug_dump().contains("v1b:3"));

    // 2. Replace v1b -> v2 (changed schema WITH migrate)
    let (rt, drv, disp2, _) = replace_running_app(rt, drv, &oxc_v2, None).unwrap();
    assert_eq!(disp2, ui_host::ReloadDisposition::MigratedFromOldSchema);
    assert!(
        drv.backend().debug_dump().contains("v2:migrated:30"),
        "expected migrated state v2:migrated:30, got:\n{}",
        drv.backend().debug_dump()
    );

    // 3. Replace v2 -> v3 (changed schema WITHOUT migrate -> FallbackInitNoMigrate)
    let (mut rt, mut drv, disp3, _) = replace_running_app(rt, drv, &oxc_v3, None).unwrap();
    assert_eq!(disp3, ui_host::ReloadDisposition::FallbackInitNoMigrate);
    assert!(drv.backend().debug_dump().contains("v3:reinit:99"));

    drv.teardown(&mut rt);
}
