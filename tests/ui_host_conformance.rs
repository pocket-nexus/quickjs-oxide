use std::cell::RefCell;
use std::rc::Rc;

use oxide_core::ui_host::{
    CMD_CREATE_NODE_WITH_ID, CMD_DESTROY_NODE, CMD_INSERT_BEFORE, CMD_REMOVE_CHILD, CMD_SET_ACTIVE,
    CMD_SET_FOCUS, CMD_SET_IMAGE, CMD_SET_PROP_BITS, CMD_SET_PROP_INT, CMD_SET_STYLE,
    CMD_SET_TEXT_UTF8, DeliveryValue, DriverError, FlatBufferUiHost, LinearAppDriver, NODE_TEXT,
    NODE_VIEW, NativePort, PRE_FLAG_CHECKPOINT, PRE_FLAG_STEP, PRE_FLAG_VIEW, ROOT_NODE_ID, Tape,
    TickInput, TouchContact, TreeUiHost, UiBackend,
};
use oxide_core::{Runtime, RuntimeOptions, Value};
use quickjs_oxide::DebugInfoMode;
use quickjs_oxide::engine::api::image::{
    compile_script_image_with_diagnostics, compile_script_image_with_ts,
};

fn compile_ts_image(source: &str, filename: &str) -> (Vec<u8>, Vec<String>) {
    compile_script_image_with_diagnostics(
        source.as_bytes(),
        filename,
        DebugInfoMode::Full,
        true,
        false,
        true,
    )
    .unwrap_or_else(|err| panic!("failed to compile {filename}: {err}"))
}

fn boot_driver<B: UiBackend + 'static>(
    image: &[u8],
    mut driver: LinearAppDriver<B>,
) -> Result<(Runtime, LinearAppDriver<B>), DriverError> {
    let mut runtime = Runtime::new(RuntimeOptions::default())?;
    driver.install(&mut runtime)?;
    let script = runtime
        .load_image(image)
        .unwrap_or_else(|err| panic!("failed to load script image: {err}"));
    runtime.run_script(script).map_err(|t| {
        let msg = runtime
            .thrown_summary(t.0)
            .and_then(|s| s.message)
            .unwrap_or_else(|| String::from("script throw"));
        DriverError::JsException {
            phase: "eval",
            message: msg,
        }
    })?;
    Ok((runtime, driver))
}

#[test]
fn protocol_mount_sequence_host_ops_and_registration_guards() {
    let src = r#"
        const log: string[] = [];
        (globalThis as any).__log = log;

        if (ui.__viewport.w !== 466 || ui.__viewport.h !== 466) {
            throw new Error("unexpected viewport");
        }
        if (ui.__tickHz !== 60) {
            throw new Error("unexpected tickHz");
        }
        const s1 = ui.__styleId("flex  p-4 bg-slate-900");
        const s2 = ui.__styleId("bg-slate-900 flex p-4 flex");
        const sEmpty = ui.__styleId("   ");
        if (s1 < 0 || s1 !== s2 || sEmpty !== -1) {
            throw new Error("styleId canonicalization failed");
        }

        // Valid DCST header loads cleanly; invalid header throws.
        const validDcst = new Uint8Array([0x44, 0x43, 0x53, 0x54, 2, 0, 0, 0]);
        ui.loadStyles(validDcst);
        let rejectedBadDcst = false;
        try {
            ui.loadStyles(new Uint8Array([1, 2, 3, 4]));
        } catch (_e) {
            rejectedBadDcst = true;
        }
        if (!rejectedBadDcst) {
            throw new Error("expected bad DCST buffer to throw");
        }

        interface BootModel {
            count: number;
        }

        function init(): BootModel {
            log.push("init");
            return { count: 42 };
        }
        function step(m: BootModel): BootModel {
            log.push("step");
            return { ...m, count: m.count + 1 };
        }
        function view(m: BootModel): void {
            log.push("view:" + m.count);
            const box = ui.createNode(0);
            const label = ui.createNode(1);
            const icon = ui.createNode(2);
            ui.insertBefore(1, box, 0);
            ui.insertBefore(box, label, 0);
            ui.insertBefore(box, icon, label);
            ui.setStyle(box, s1);
            ui.setProp(box, 3, m.count);
            ui.setText(label, "initial");
            ui.replaceText(label, "Count=" + m.count);
            ui.setImage(icon, 9);
            ui.setFocus(box);
            ui.setActive(icon, true);
            ui.setDebugName(label, "count-label");
            if (ui.measureText("abcd", 1) !== 32) {
                throw new Error("unexpected measureText width");
            }
        }
        function checkpoint(m: BootModel): void {
            log.push("checkpoint:" + m.count);
        }
        function post(): number {
            log.push("post");
            Promise.resolve().then(() => {
                log.push("microtask");
            });
            return 5;
        }

        ui.__pui_mount({
            version: 1,
            schema: "boot-v1-hash",
            init,
            pre: (_t: number, _b: number, _tc: any, _h: any) => 0,
            step,
            view,
            checkpoint,
            post,
        });
    "#;

    let (image, _) = compile_ts_image(src, "mount_seq.ts");
    let (mut rt, mut driver) =
        boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    driver.mount(&mut rt).unwrap();

    assert_eq!(driver.schema(), "boot-v1-hash");
    assert_eq!(driver.next_wake(), 5);
    assert_eq!(
        driver.backend().loaded_styles().unwrap(),
        b"DCST\x02\x00\x00\x00"
    );
    assert_eq!(driver.backend().collect_visible_text(), "Count=42");
    let label_id = driver.backend().find_by_debug_name("count-label").unwrap();
    assert_eq!(driver.backend().text_of(label_id), Some("Count=42"));
    assert!(driver.backend().dump_tree().contains("Count=42"));

    // Verify exact Mount sequence: init -> view -> checkpoint -> post -> microtask drain!
    let verify_img = compile_script_image_with_ts(
        b"globalThis.__joined = globalThis.__log.join(' -> ');",
        "verify.js",
        DebugInfoMode::Full,
        false,
    )
    .unwrap();
    let verify_fn = rt.load_image(&verify_img).unwrap();
    rt.run_script(verify_fn).unwrap();
    let global = rt.global_object();
    let joined_val = rt.get_str(global, "__joined").unwrap();
    assert_eq!(
        rt.string_lossy(joined_val).as_deref(),
        Some("init -> view:42 -> checkpoint:42 -> post -> microtask")
    );
    driver.teardown(&mut rt);

    // Guard 1: script never calls `ui.__pui_mount`.
    let no_mount_img =
        compile_script_image_with_ts(b"const x = 1;", "no_mount.js", DebugInfoMode::Full, false)
            .unwrap();
    let (mut rt1, mut drv1) =
        boot_driver(&no_mount_img, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    assert_eq!(drv1.mount(&mut rt1), Err(DriverError::NotRegistered));

    // Guard 2: script calls `ui.__pui_mount` twice.
    let dup_src = b"
        const app = { version: 1, init: () => ({}), pre: () => 0, step: (m) => m, view: () => {}, post: () => -1 };
        ui.__pui_mount(app);
        try { ui.__pui_mount(app); } catch (_e) {}
    ";
    let dup_img =
        compile_script_image_with_ts(dup_src, "dup_mount.js", DebugInfoMode::Full, false).unwrap();
    let (mut rt2, mut drv2) =
        boot_driver(&dup_img, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    assert_eq!(
        drv2.mount(&mut rt2),
        Err(DriverError::MultipleRegistrations(2))
    );

    // Guard 3: unsupported protocol version.
    let bad_ver_src = b"
        ui.__pui_mount({ version: 2, init: () => ({}), pre: () => 0, step: (m) => m, view: () => {}, post: () => -1 });
    ";
    let bad_ver_img =
        compile_script_image_with_ts(bad_ver_src, "bad_ver.js", DebugInfoMode::Full, false)
            .unwrap();
    let (mut rt3, mut drv3) =
        boot_driver(&bad_ver_img, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    assert_eq!(
        drv3.mount(&mut rt3),
        Err(DriverError::UnsupportedVersion(2))
    );
}

#[test]
fn idle_frame_skipping_scheduled_wake_and_button_release_edge() {
    let src = r#"
        let preEntries = 0;
        let nextWake = 10;
        let lastButtonsSeen = -1;
        (globalThis as any).__stats = () => `${preEntries}:${lastButtonsSeen}`;

        interface TimerModel {
            fires: number;
        }
        function init(): TimerModel {
            return { fires: 0 };
        }
        function pre(tick: number, buttons: number, _touches: any, _hits: any): number {
            preEntries = preEntries + 1;
            lastButtonsSeen = buttons;
            if (tick === 10) {
                nextWake = -1;
                return 1; // step + view
            }
            if (buttons !== 0) {
                return 1;
            }
            return 0;
        }
        function step(m: TimerModel): TimerModel {
            return { ...m, fires: m.fires + 1 };
        }
        let labelNode = 0;
        function view(m: TimerModel): void {
            if (labelNode === 0) {
                labelNode = ui.createNode(1);
                ui.insertBefore(1, labelNode, 0);
            }
            ui.setText(labelNode, "fires:" + m.fires);
        }
        function post(): number {
            return nextWake;
        }
        ui.__pui_mount({
            version: 1,
            schema: "idle-test",
            init,
            pre,
            step,
            view,
            post,
        });
    "#;

    let (image, _) = compile_ts_image(src, "idle_skip.ts");
    let (mut rt, mut driver) =
        boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    driver.mount(&mut rt).unwrap();
    assert_eq!(driver.next_wake(), 10);

    let read_stats = |rt: &mut Runtime| -> String {
        let global = rt.global_object();
        let fn_val = rt.get_str(global, "__stats").unwrap();
        let res = rt.call(fn_val, Value::UNDEFINED, &[]).unwrap();
        rt.string_lossy(res).unwrap()
    };

    // Ticks 1..=9 are before `next_wake = 10` with zero input: JS must NOT be entered!
    for t in 1..10 {
        let out = driver.tick(&mut rt, TickInput::idle(t)).unwrap();
        assert!(out.skipped_idle, "tick {t} should skip JS");
    }
    assert_eq!(read_stats(&mut rt), "0:-1");

    // Tick 10 hits scheduled wake: enters JS once, runs step & view, sets next_wake = -1.
    let wake_out = driver.tick(&mut rt, TickInput::idle(10)).unwrap();
    assert!(!wake_out.skipped_idle);
    assert!(wake_out.did_step && wake_out.did_view);
    assert_eq!(wake_out.next_wake, -1);
    assert_eq!(read_stats(&mut rt), "1:0");
    assert_eq!(driver.backend().collect_visible_text(), "fires:1");

    // Ticks 11..=25 have next_wake == -1 and no input: JS must NOT be entered!
    for t in 11..=25 {
        let out = driver.tick(&mut rt, TickInput::idle(t)).unwrap();
        assert!(out.skipped_idle);
    }
    assert_eq!(read_stats(&mut rt), "1:0");

    // Tick 26: button down (`buttons = 4`) enters JS.
    let btn_down = driver.tick(&mut rt, TickInput::buttons(26, 4)).unwrap();
    assert!(!btn_down.skipped_idle);
    assert_eq!(read_stats(&mut rt), "2:4");
    assert_eq!(driver.backend().collect_visible_text(), "fires:2");

    // Tick 27: button release (`buttons = 0` after `4`) MUST enter JS once so `pre`
    // observes the up-edge!
    let btn_up = driver.tick(&mut rt, TickInput::idle(27)).unwrap();
    assert!(!btn_up.skipped_idle);
    assert_eq!(read_stats(&mut rt), "3:0");

    // Tick 28: now steady idle (`buttons = 0` after `0`) skips JS again!
    let steady_idle = driver.tick(&mut rt, TickInput::idle(28)).unwrap();
    assert!(steady_idle.skipped_idle);
    assert_eq!(read_stats(&mut rt), "3:0");

    driver.teardown(&mut rt);
}

#[test]
fn owning_step_preserves_packed_struct_reuse_with_zero_gc_over_10000_ticks() {
    let src = r#"
        interface CounterModel {
            ticks: number;
            value: number;
            delta: number;
        }

        let boxNode = 0;
        let pendingDelta = 0;

        function init(): CounterModel {
            return { ticks: 0, value: 0, delta: 1 };
        }

        function pre(_tick: number, buttons: number, _touches: any, _hits: any): number {
            pendingDelta = (buttons & 7) + 1;
            return 1; // step + view every active frame
        }

        function step(m: CounterModel): CounterModel {
            return {
                ...m,
                ticks: m.ticks + 1,
                value: m.value + m.delta,
                delta: pendingDelta,
            };
        }

        function view(m: CounterModel): void {
            if (boxNode === 0) {
                boxNode = ui.createNode(0);
                ui.insertBefore(1, boxNode, 0);
            }
            ui.setStyle(boxNode, m.ticks & 3);
            ui.setProp(boxNode, 1, m.value);
            ui.setProp(boxNode, 2, m.ticks);
        }

        function checkpoint(m: CounterModel): void {
            ui.setProp(boxNode, 9, m.ticks);
        }

        function encode(m: CounterModel): string {
            return m.ticks + "," + m.value + "," + m.delta;
        }

        function post(): number {
            return 0; // wake every tick
        }

        ui.__pui_mount({
            version: 1,
            schema: "counter-packed-v1",
            init,
            pre,
            step,
            view,
            checkpoint,
            encode,
            post,
        });
    "#;

    let (image, diagnostics) = compile_ts_image(src, "packed_10k.ts");
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("fn step") && line.contains("unique=true")),
        "expected Perceus planner to grant unique=true on step: {diagnostics:?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("fn view") && line.contains("borrow=0x01")),
        "expected Perceus planner to grant borrow=0x01 on view: {diagnostics:?}"
    );

    let (mut rt, mut driver) = boot_driver(
        &image,
        LinearAppDriver::new(FlatBufferUiHost::with_capacity(32, 256)),
    )
    .unwrap();
    driver.mount(&mut rt).unwrap();

    let report_before = rt.memory_report();
    let host_fp_before = driver.backend().buffer_allocation_fingerprint();
    assert!(
        rt.linear_state().as_struct().is_some(),
        "linear state root must remain an un-inflated 0xFFFF PackedStruct"
    );

    for tick in 0..10_000u64 {
        let buttons = ((tick % 5) as u32) | 8;
        let out = driver
            .tick(&mut rt, TickInput::buttons(tick, buttons))
            .unwrap();
        assert!(!out.skipped_idle && out.did_step && out.did_view);
    }

    let report_after = rt.memory_report();
    assert_eq!(
        report_after.gc.collections, report_before.gc.collections,
        "expected 0 GC collections over 10,000 PackedStruct linear ticks"
    );
    assert_eq!(
        report_after.packed.live, report_before.packed.live,
        "PackedStruct live slot count must stay constant under in-place reuse"
    );
    assert_eq!(
        report_after.objects.live, report_before.objects.live,
        "PackedStruct model must never cold-inflate or allocate objects in steady state"
    );
    assert_eq!(
        driver.backend().buffer_allocation_fingerprint(),
        host_fp_before,
        "FlatBufferUiHost must do zero buffer reallocations over 10,000 steady-state ticks"
    );

    let encoded = driver.encode_model(&mut rt).unwrap();
    assert!(
        encoded.starts_with("10000,"),
        "unexpected final model encoding: {encoded}"
    );
    driver.teardown(&mut rt);
}

#[test]
fn keep_alive_detach_and_reinsert_preserves_subtree_and_press_hit_testing() {
    let src = r#"
        interface TabModel {
            showList: number;
        }

        let listContainer = 0;
        let emptyFallback = 0;
        let mountedOnce = false;
        let wantToggle = false;

        function init(): TabModel {
            return { showList: 1 };
        }

        function pre(_tick: number, buttons: number, touches: Uint32Array | null, hits: Int32Array | null): number {
            if (buttons === 1 || (touches !== null && hits !== null && hits[0] > 0)) {
                wantToggle = true;
                return 1;
            }
            return 0;
        }

        function step(m: TabModel): TabModel {
            if (!wantToggle) return m;
            wantToggle = false;
            return { ...m, showList: m.showList === 1 ? 0 : 1 };
        }

        function view(m: TabModel): void {
            if (!mountedOnce) {
                mountedOnce = true;
                listContainer = ui.createNode(0);
                const row1 = ui.createNode(0);
                const row1Text = ui.createNode(1);
                ui.setText(row1Text, "buy milk");
                const delBtn = ui.createNode(0);
                ui.setDebugName(delBtn, "delete-milk");
                const delTxt = ui.createNode(1);
                ui.setText(delTxt, "Delete");
                ui.insertBefore(row1, row1Text, 0);
                ui.insertBefore(delBtn, delTxt, 0);
                ui.insertBefore(row1, delBtn, 0);
                ui.insertBefore(listContainer, row1, 0);

                emptyFallback = ui.createNode(1);
                ui.setText(emptyFallback, "No items");
            }
            if (m.showList === 1) {
                try { ui.removeChild(1, emptyFallback); } catch (_e) {}
                ui.insertBefore(1, listContainer, 0);
            } else {
                ui.removeChild(1, listContainer);
                ui.insertBefore(1, emptyFallback, 0);
            }
        }

        ui.__pui_mount({
            version: 1,
            schema: "keep-alive-v1",
            init,
            pre,
            step,
            view,
            post: () => -1,
        });
    "#;

    let (image, _) = compile_ts_image(src, "keep_alive.ts");
    let (mut rt, mut driver) =
        boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    driver.mount(&mut rt).unwrap();

    let cs_shown = driver.scene_checksum();
    let live_initial = driver.backend().live_node_count();
    assert_eq!(driver.backend().collect_visible_text(), "buy milk\nDelete");

    // Locate `"buy milk"` via deterministic layout bounds & hit-test its center!
    let (milk_id, cx, cy) = driver.backend().locate_press_target("buy milk").unwrap();
    assert_eq!(driver.backend().hit_test(cx, cy), milk_id);
    let (del_id, dcx, dcy) = driver.backend().locate_press_target("delete-milk").unwrap();
    // Inside `delBtn`, `delTxt` is its mounted child so back-to-front hit-test hits `delTxt` (child of `del_id`).
    let hit_inside_del = driver.backend().hit_test(dcx, dcy);
    assert_eq!(driver.backend().parent_of(hit_inside_del), Some(del_id));

    // Press `"buy milk"` using a touch contact to hide the `keepAlive` list!
    let down_in = driver.make_touch_input(1, 0, &[TouchContact::down(0, cx as u16, cy as u16)]);
    assert_eq!(down_in.hits, vec![milk_id as i32]);
    driver.tick(&mut rt, down_in).unwrap();

    assert_eq!(driver.backend().collect_visible_text(), "No items");
    assert_ne!(driver.scene_checksum(), cs_shown);
    // Detached `keepAlive` nodes stay alive, NOT mounted, and cannot be hit-tested!
    assert_eq!(driver.backend().live_node_count(), live_initial);
    assert!(driver.backend().is_alive(milk_id));
    assert!(!driver.backend().is_mounted(milk_id));
    assert!(driver.backend().find_by_text("buy milk").is_empty());
    assert_eq!(driver.backend().find_by_debug_name("delete-milk"), None);

    // Toggle back on tick 2: `keepAlive` branch re-mounts with zero new node creations
    // and reproduces the EXACT initial scene checksum!
    let ops_before_remount = driver.host_op_count();
    driver.tick(&mut rt, TickInput::buttons(2, 1)).unwrap();
    assert_eq!(driver.scene_checksum(), cs_shown);
    assert_eq!(driver.backend().live_node_count(), live_initial);
    // Only `removeChild` + `insertBefore` (2 host ops!) ran to restore the whole 5-node subtree!
    assert_eq!(driver.host_op_count() - ops_before_remount, 2);

    driver.teardown(&mut rt);
}

#[test]
fn step_throw_recovers_checkpoint_in_prod_and_loses_zero_state_in_dev_atomic_mode() {
    let src = r#"
        interface BankModel {
            balance: number;
        }

        let action = 0;
        let savedCheckpoint = "100";
        let lastRecoveredError = "";
        let labelNode = 0;

        function init(): BankModel {
            return { balance: 100 };
        }

        function pre(_tick: number, buttons: number, _t: any, _h: any): number {
            action = buttons;
            if (buttons === 1) return 1;     // +10, no checkpoint
            if (buttons === 2) return 1 | 4; // +10 AND checkpoint!
            if (buttons === 9) return 1;     // throw inside step!
            return 0;
        }

        function step(m: BankModel): BankModel {
            if (action === 9) {
                throw new Error("tx exploded");
            }
            return { ...m, balance: m.balance + 10 };
        }

        function view(m: BankModel): void {
            if (labelNode === 0) {
                labelNode = ui.createNode(1);
                ui.insertBefore(1, labelNode, 0);
            }
            ui.setText(labelNode, "bal=" + m.balance + "|err=" + lastRecoveredError);
        }

        function checkpoint(m: BankModel): void {
            savedCheckpoint = "" + m.balance;
        }

        function encode(m: BankModel): string {
            return "" + m.balance;
        }

        function decode(text: string): BankModel {
            return { balance: +text };
        }

        function recover(message: string): BankModel {
            lastRecoveredError = message;
            return decode(savedCheckpoint);
        }

        ui.__pui_mount({
            version: 1,
            schema: "bank-v1",
            init,
            pre,
            step,
            view,
            checkpoint,
            encode,
            decode,
            recover,
            post: () => -1,
        });
    "#;

    let (image, _) = compile_ts_image(src, "step_recover.ts");

    // 1. Production mode (`dev_atomic_mode = false`): rolls back to last checkpoint (`120`).
    {
        let (mut rt, mut driver) =
            boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
        driver.mount(&mut rt).unwrap();
        assert_eq!(driver.backend().collect_visible_text(), "bal=100|err=");

        driver.tick(&mut rt, TickInput::buttons(1, 1)).unwrap(); // 110 (no checkpoint)
        let cp_out = driver.tick(&mut rt, TickInput::buttons(2, 2)).unwrap(); // 120 (+ checkpoint!)
        assert!(cp_out.did_checkpoint);
        driver.tick(&mut rt, TickInput::buttons(3, 1)).unwrap(); // 130 (uncheckpointed)
        assert_eq!(driver.backend().collect_visible_text(), "bal=130|err=");

        let err_out = driver.tick(&mut rt, TickInput::buttons(4, 9)).unwrap();
        assert!(err_out.recovered_from_error);
        assert!(err_out.did_view);
        assert!(
            err_out
                .step_error
                .as_deref()
                .unwrap_or("")
                .contains("tx exploded")
        );
        // Restored checkpoint `120` and reported error!
        assert_eq!(
            driver.backend().collect_visible_text(),
            "bal=120|err=Error: tx exploded"
        );

        // Next tick continues cleanly from linear root `120` -> `130`!
        driver.tick(&mut rt, TickInput::buttons(5, 1)).unwrap();
        assert_eq!(
            driver.backend().collect_visible_text(),
            "bal=130|err=Error: tx exploded"
        );
        driver.teardown(&mut rt);
    }

    // 2. Development atomic mode (`dev_atomic_mode = true`): loses ZERO state (`130` preserved!).
    {
        let (mut rt, mut driver) =
            boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
        driver.set_dev_atomic_mode(true);
        driver.mount(&mut rt).unwrap();

        driver.tick(&mut rt, TickInput::buttons(1, 1)).unwrap(); // 110
        driver.tick(&mut rt, TickInput::buttons(2, 2)).unwrap(); // 120 (+ checkpoint)
        driver.tick(&mut rt, TickInput::buttons(3, 1)).unwrap(); // 130 (uncheckpointed)

        let err_out = driver.tick(&mut rt, TickInput::buttons(4, 9)).unwrap();
        assert!(err_out.recovered_from_error);
        // Zero state lost: balance is STILL `130`, while `recover` still received the error!
        assert_eq!(
            driver.backend().collect_visible_text(),
            "bal=130|err=Error: tx exploded"
        );

        driver.tick(&mut rt, TickInput::buttons(5, 1)).unwrap();
        assert_eq!(
            driver.backend().collect_visible_text(),
            "bal=140|err=Error: tx exploded"
        );
        driver.teardown(&mut rt);
    }
}

#[test]
fn view_throw_leaves_linear_root_intact_and_continues_to_checkpoint_and_post() {
    let src = r#"
        interface SafeModel {
            count: number;
        }

        let throwInView = false;
        let lastCheckpoint = -1;
        let postRuns = 0;
        let labelNode = 0;

        function init(): SafeModel {
            return { count: 10 };
        }

        function pre(_tick: number, buttons: number, _t: any, _h: any): number {
            throwInView = buttons === 2;
            return 1 | 4; // step + view + checkpoint
        }

        function step(m: SafeModel): SafeModel {
            return { ...m, count: m.count + 5 };
        }

        function view(m: SafeModel): void {
            if (labelNode === 0) {
                labelNode = ui.createNode(1);
                ui.insertBefore(1, labelNode, 0);
            }
            if (throwInView) {
                ui.setText(labelNode, "fallback-boundary");
                throw new Error("view boundary error");
            }
            ui.setText(labelNode, "ok:" + m.count + ":cp=" + lastCheckpoint + ":post=" + postRuns);
        }

        function checkpoint(m: SafeModel): void {
            lastCheckpoint = m.count;
        }

        function post(): number {
            postRuns = postRuns + 1;
            return -1;
        }

        ui.__pui_mount({
            version: 1,
            schema: "view-throw-v1",
            init,
            pre,
            step,
            view,
            checkpoint,
            post,
        });
    "#;

    let (image, _) = compile_ts_image(src, "view_throw.ts");
    let (mut rt, mut driver) =
        boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    driver.mount(&mut rt).unwrap();

    // Tick 1: `step` updates `10 -> 15`, `view` throws, `checkpoint` still runs (`lastCheckpoint = 15`), `post` runs (`postRuns = 2`)!
    let out = driver.tick(&mut rt, TickInput::buttons(1, 2)).unwrap();
    assert_eq!(out.flags, PRE_FLAG_STEP | PRE_FLAG_CHECKPOINT);
    assert_ne!(PRE_FLAG_VIEW, 0);
    assert!(!out.recovered_from_error);
    assert_eq!(
        out.view_error.as_deref(),
        Some("Error: view boundary error")
    );
    assert!(out.did_step && out.did_view && out.did_checkpoint);
    assert_eq!(driver.backend().collect_visible_text(), "fallback-boundary");
    assert!(
        rt.linear_state().as_struct().is_some(),
        "linear root PackedStruct must stay un-inflated and intact after view throw"
    );

    // Tick 2: normal `step` (`15 -> 20`) + `view` confirms `lastCheckpoint === 15` and `postRuns === 2`!
    let out2 = driver.tick(&mut rt, TickInput::buttons(2, 1)).unwrap();
    assert_eq!(out2.view_error, None);
    assert_eq!(
        driver.backend().collect_visible_text(),
        "ok:20:cp=15:post=2"
    );
    driver.teardown(&mut rt);
}

#[test]
fn async_native_ports_deliver_between_ticks_and_promise_jobs_drain() {
    let seen_requests: Rc<RefCell<Vec<(u32, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let seen_clone = Rc::clone(&seen_requests);

    let port = NativePort::new().with_fn("fetchKey", 2, move |cx, call| {
        let req_id = call.arg(cx, 0).as_int32().unwrap_or(0) as u32;
        let key = cx.string_lossy(call.arg(cx, 1)).unwrap_or_default();
        seen_clone.borrow_mut().push((req_id, key));
        Ok(Value::UNDEFINED)
    });

    let src = r#"
        interface PortModel {
            text: string;
            byteSum: number;
        }

        let pendingText = "";
        let pendingBytes = -1;
        let shouldRequest = false;
        let labelNode = 0;

        function init(): PortModel {
            return { text: "loading", byteSum: 0 };
        }

        function deliver(request: number, ok: boolean, value: any): void {
            if (!ok) {
                pendingText = "err:" + value;
            } else if (request === 101) {
                pendingText = "" + value;
            } else if (request === 102) {
                const bytes = value as Uint8Array;
                let s = 0;
                for (let i = 0; i < bytes.length; i = i + 1) {
                    s = s + bytes[i];
                }
                pendingBytes = s;
            }
        }

        function pre(_tick: number, buttons: number, _t: any, _h: any): number {
            if (buttons === 1) {
                shouldRequest = true;
            }
            if (pendingText !== "" || pendingBytes >= 0) {
                return 1;
            }
            return 0;
        }

        function step(m: PortModel): PortModel {
            const nextText = pendingText !== "" ? pendingText : m.text;
            const nextSum = pendingBytes >= 0 ? pendingBytes : m.byteSum;
            pendingText = "";
            pendingBytes = -1;
            return { ...m, text: nextText, byteSum: nextSum };
        }

        function view(m: PortModel): void {
            if (labelNode === 0) {
                labelNode = ui.createNode(1);
                ui.insertBefore(1, labelNode, 0);
            }
            ui.setText(labelNode, m.text + "|" + m.byteSum);
        }

        function post(): number {
            if (shouldRequest) {
                shouldRequest = false;
                ui.__pui_ports.storage.fetchKey(101, "user.greeting");
                ui.__pui_ports.storage.fetchKey(102, "user.blob");
            }
            return -1;
        }

        ui.__pui_mount({
            version: 1,
            schema: "ports-v1",
            init,
            pre,
            step,
            view,
            deliver,
            post,
        });
    "#;

    let (image, _) = compile_ts_image(src, "ports_app.ts");
    let mut driver = LinearAppDriver::new(TreeUiHost::new());
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    // Register port BEFORE `install` to verify pre-install port queuing works too!
    driver.register_port(&mut rt, "storage", port).unwrap();
    driver.install(&mut rt).unwrap();
    let script = rt.load_image(&image).unwrap();
    rt.run_script(script).unwrap();
    driver.mount(&mut rt).unwrap();
    assert_eq!(driver.backend().collect_visible_text(), "loading|0");

    // Tick 1: button 1 triggers two port requests during `post()`.
    driver.tick(&mut rt, TickInput::buttons(1, 1)).unwrap();
    assert_eq!(
        *seen_requests.borrow(),
        vec![
            (101, String::from("user.greeting")),
            (102, String::from("user.blob")),
        ]
    );

    // Queue native completions between ticks; even an idle TickInput wakes up!
    driver.queue_delivery(
        101,
        true,
        DeliveryValue::String(String::from("Hello Perceus")),
    );
    driver.queue_delivery(102, true, DeliveryValue::Bytes(vec![10, 20, 30, 40]));
    assert_eq!(driver.pending_delivery_count(), 2);

    let out2 = driver.tick(&mut rt, TickInput::idle(2)).unwrap();
    assert!(!out2.skipped_idle);
    assert_eq!(out2.deliveries_processed, 2);
    assert_eq!(driver.pending_delivery_count(), 0);
    assert_eq!(driver.backend().collect_visible_text(), "Hello Perceus|100");

    driver.teardown(&mut rt);
}

#[test]
fn direct_calls_vs_flush_commands_produce_identical_scene_checksums() {
    // Build the exact same complex scene via direct `ui.*` calls vs a single
    // `ui.flushCommands(CMD_BUF, len)` call per frame!
    let make_app_src = |use_cmd_buf: bool| -> String {
        format!(
            r#"
            const USE_CMD = {use_cmd_buf};
            const CMD = new Int32Array(512);
            const F64 = new Float64Array(1);
            const I32 = new Int32Array(F64.buffer);
            let off = 0;

            function emitProp(id: number, propId: number, val: number): void {{
                F64[0] = val;
                CMD[off] = {CMD_SET_PROP_BITS};
                CMD[off + 1] = id;
                CMD[off + 2] = propId;
                CMD[off + 3] = I32[0];
                CMD[off + 4] = I32[1];
                off = off + 5;
            }}

            function emitAsciiText(id: number, s: string): void {{
                const len = s.length;
                const words = (len + 3) >> 2;
                CMD[off] = {CMD_SET_TEXT_UTF8};
                CMD[off + 1] = id;
                CMD[off + 2] = len;
                off = off + 3;
                for (let w = 0; w < words; w = w + 1) {{
                    let acc = 0;
                    for (let b = 0; b < 4; b = b + 1) {{
                        const idx = w * 4 + b;
                        if (idx < len) {{
                            acc = acc | ((s.charCodeAt(idx) & 0xff) << (b * 8));
                        }}
                    }}
                    CMD[off] = acc;
                    off = off + 1;
                }}
            }}

            interface SceneModel {{
                phase: number;
            }}

            function init(): SceneModel {{
                return {{ phase: 0 }};
            }}

            function pre(_tick: number, buttons: number, _t: any, _h: any): number {{
                return buttons !== 0 ? 1 : 0;
            }}

            function step(m: SceneModel): SceneModel {{
                return {{ ...m, phase: m.phase + 1 }};
            }}

            function view(m: SceneModel): void {{
                off = 0;
                if (m.phase === 0) {{
                    if (!USE_CMD) {{
                        const card = ui.createNode({NODE_VIEW});   // id 2
                        const title = ui.createNode({NODE_TEXT});  // id 3
                        const sub = ui.createNode({NODE_TEXT});    // id 4
                        const icon = ui.createNode(2);             // id 5
                        ui.insertBefore({ROOT_NODE_ID}, card, 0);
                        ui.insertBefore(card, title, 0);
                        ui.insertBefore(card, sub, 0);
                        ui.insertBefore(card, icon, sub);
                        ui.setStyle(card, 7);
                        ui.setProp(card, 1, 3.25);
                        ui.setProp(card, 4, 255);
                        ui.setText(title, "Card Header");
                        ui.setText(sub, "Subtitle 0");
                        ui.setImage(icon, 12);
                        ui.setFocus(card);
                        ui.setActive(icon, true);
                    }} else {{
                        CMD[off++] = {CMD_CREATE_NODE_WITH_ID}; CMD[off++] = 2; CMD[off++] = {NODE_VIEW};
                        CMD[off++] = {CMD_CREATE_NODE_WITH_ID}; CMD[off++] = 3; CMD[off++] = {NODE_TEXT};
                        CMD[off++] = {CMD_CREATE_NODE_WITH_ID}; CMD[off++] = 4; CMD[off++] = {NODE_TEXT};
                        CMD[off++] = {CMD_CREATE_NODE_WITH_ID}; CMD[off++] = 5; CMD[off++] = 2;
                        CMD[off++] = {CMD_INSERT_BEFORE}; CMD[off++] = {ROOT_NODE_ID}; CMD[off++] = 2; CMD[off++] = 0;
                        CMD[off++] = {CMD_INSERT_BEFORE}; CMD[off++] = 2; CMD[off++] = 3; CMD[off++] = 0;
                        CMD[off++] = {CMD_INSERT_BEFORE}; CMD[off++] = 2; CMD[off++] = 4; CMD[off++] = 0;
                        CMD[off++] = {CMD_INSERT_BEFORE}; CMD[off++] = 2; CMD[off++] = 5; CMD[off++] = 4;
                        CMD[off++] = {CMD_SET_STYLE}; CMD[off++] = 2; CMD[off++] = 7;
                        emitProp(2, 1, 3.25);
                        CMD[off++] = {CMD_SET_PROP_INT}; CMD[off++] = 2; CMD[off++] = 4; CMD[off++] = 255;
                        emitAsciiText(3, "Card Header");
                        emitAsciiText(4, "Subtitle 0");
                        CMD[off++] = {CMD_SET_IMAGE}; CMD[off++] = 5; CMD[off++] = 12;
                        CMD[off++] = {CMD_SET_FOCUS}; CMD[off++] = 2;
                        CMD[off++] = {CMD_SET_ACTIVE}; CMD[off++] = 5; CMD[off++] = 1;
                    }}
                }} else if (m.phase === 1) {{
                    if (!USE_CMD) {{
                        ui.removeChild(2, 4);
                        ui.setText(3, "Phase 1");
                        ui.setProp(2, 1, 9.75);
                        ui.setActive(5, false);
                    }} else {{
                        CMD[off++] = {CMD_REMOVE_CHILD}; CMD[off++] = 2; CMD[off++] = 4;
                        emitAsciiText(3, "Phase 1");
                        emitProp(2, 1, 9.75);
                        CMD[off++] = {CMD_SET_ACTIVE}; CMD[off++] = 5; CMD[off++] = 0;
                    }}
                }} else if (m.phase === 2) {{
                    if (!USE_CMD) {{
                        ui.insertBefore(2, 4, 3);
                        ui.destroyNode(5);
                        ui.setFocus(0);
                    }} else {{
                        CMD[off++] = {CMD_INSERT_BEFORE}; CMD[off++] = 2; CMD[off++] = 4; CMD[off++] = 3;
                        CMD[off++] = {CMD_DESTROY_NODE}; CMD[off++] = 5;
                        CMD[off++] = {CMD_SET_FOCUS}; CMD[off++] = 0;
                    }}
                }}
            }}

            function post(): number {{
                if (USE_CMD && off > 0) {{
                    ui.flushCommands(CMD, off);
                    off = 0;
                }}
                return -1;
            }}

            ui.__pui_mount({{
                version: 1,
                schema: "cmd-vs-direct",
                init,
                pre,
                step,
                view,
                post,
            }});
            "#
        )
    };

    let (direct_img, _) = compile_ts_image(&make_app_src(false), "direct.ts");
    let (cmd_img, _) = compile_ts_image(&make_app_src(true), "cmd_buf.ts");

    let (mut rt_dir, mut drv_dir) =
        boot_driver(&direct_img, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    let (mut rt_cmd, mut drv_cmd) =
        boot_driver(&cmd_img, LinearAppDriver::new(FlatBufferUiHost::new())).unwrap();

    drv_dir.mount(&mut rt_dir).unwrap();
    drv_cmd.mount(&mut rt_cmd).unwrap();
    assert_eq!(drv_dir.scene_checksum(), drv_cmd.scene_checksum());
    assert_eq!(drv_dir.host_op_count(), drv_cmd.host_op_count());
    assert_eq!(drv_cmd.flush_call_count(), 1);

    for tick in 1..=2 {
        drv_dir
            .tick(&mut rt_dir, TickInput::buttons(tick, 1))
            .unwrap();
        drv_cmd
            .tick(&mut rt_cmd, TickInput::buttons(tick, 1))
            .unwrap();
        assert_eq!(
            drv_dir.scene_checksum(),
            drv_cmd.scene_checksum(),
            "checksum diverged at tick {tick}"
        );
        assert_eq!(drv_dir.host_op_count(), drv_cmd.host_op_count());
        assert_eq!(drv_cmd.flush_call_count(), 1 + tick);
    }

    drv_dir.teardown(&mut rt_dir);
    drv_cmd.teardown(&mut rt_cmd);
}

#[test]
fn record_tape_on_tree_host_and_replay_deterministically_on_flat_buffer_host_plus_reload() {
    let src = r#"
        interface TodoApp {
            doneCount: number;
            banner: string;
        }

        let rowMilk = 0;
        let rowMilkText = 0;
        let rowBread = 0;
        let rowBreadText = 0;
        let summaryText = 0;
        let queuedAdd = 0;
        let queuedBanner = "";

        function init(): TodoApp {
            return { doneCount: 0, banner: "ready" };
        }

        function deliver(req: number, ok: boolean, val: any): void {
            if (ok && req === 7) {
                queuedBanner = "" + val;
            }
        }

        function pre(_tick: number, buttons: number, touches: Uint32Array | null, hits: Int32Array | null): number {
            if (touches !== null && hits !== null && touches.length > 0) {
                const phase = (touches[0] >>> 28) & 3;
                if (phase === 0 && (hits[0] === rowMilkText || hits[0] === rowMilk)) {
                    queuedAdd = queuedAdd + 1;
                }
                if (phase === 0 && (hits[0] === rowBreadText || hits[0] === rowBread)) {
                    queuedAdd = queuedAdd + 10;
                }
            }
            if ((buttons & 1) !== 0) {
                queuedAdd = queuedAdd + 100;
            }
            if (queuedAdd !== 0 || queuedBanner !== "") {
                return 1;
            }
            return 0;
        }

        function step(m: TodoApp): TodoApp {
            const add = queuedAdd;
            const b = queuedBanner !== "" ? queuedBanner : m.banner;
            queuedAdd = 0;
            queuedBanner = "";
            return { ...m, doneCount: m.doneCount + add, banner: b };
        }

        function view(m: TodoApp): void {
            if (rowMilk === 0) {
                rowMilk = ui.createNode(0);
                rowMilkText = ui.createNode(1);
                ui.setText(rowMilkText, "buy milk");
                ui.insertBefore(rowMilk, rowMilkText, 0);
                ui.insertBefore(1, rowMilk, 0);

                rowBread = ui.createNode(0);
                rowBreadText = ui.createNode(1);
                ui.setText(rowBreadText, "bake bread");
                ui.insertBefore(rowBread, rowBreadText, 0);
                ui.insertBefore(1, rowBread, 0);

                summaryText = ui.createNode(1);
                ui.insertBefore(1, summaryText, 0);
            }
            ui.setStyle(rowMilk, m.doneCount & 1);
            ui.setProp(summaryText, 5, m.doneCount);
            ui.setText(summaryText, m.banner + ":" + m.doneCount);
        }

        function encode(m: TodoApp): string {
            return m.doneCount + "|" + m.banner;
        }

        function decode(s: string): TodoApp {
            const sep = s.indexOf("|");
            return {
                doneCount: +s.slice(0, sep),
                banner: s.slice(sep + 1),
            };
        }

        ui.__pui_mount({
            version: 1,
            schema: "todo-replay-v1",
            init,
            deliver,
            pre,
            step,
            view,
            encode,
            decode,
            post: () => -1,
        });
    "#;

    let (image, _) = compile_ts_image(src, "tape_replay.ts");

    // Record a 6-frame tape on `TreeUiHost` combining touches, idle skips,
    // button edges, and async port deliveries!
    let (mut tree_rt, mut tree_drv) =
        boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    tree_drv.start_recording();
    tree_drv.mount(&mut tree_rt).unwrap();

    let (_, milk_x, milk_y) = tree_drv.backend().locate_press_target("buy milk").unwrap();
    let (_, bread_x, bread_y) = tree_drv
        .backend()
        .locate_press_target("bake bread")
        .unwrap();

    // Frame 0: touch down on "buy milk" (+1)
    let f0 =
        tree_drv.make_touch_input(0, 0, &[TouchContact::down(0, milk_x as u16, milk_y as u16)]);
    tree_drv.tick(&mut tree_rt, f0).unwrap();

    // Frame 1: touch up on "buy milk"
    let f1 = tree_drv.make_touch_input(1, 0, &[TouchContact::up(0, milk_x as u16, milk_y as u16)]);
    tree_drv.tick(&mut tree_rt, f1).unwrap();

    // Frame 2: idle skipped frame
    let out_idle = tree_drv.tick(&mut tree_rt, TickInput::idle(2)).unwrap();
    assert!(out_idle.skipped_idle);

    // Frame 3: async delivery + touch down on "bake bread" (+10, banner = "synced")
    tree_drv.queue_delivery(7, true, DeliveryValue::String(String::from("synced")));
    let f3 = tree_drv.make_touch_input(
        3,
        0,
        &[TouchContact::down(1, bread_x as u16, bread_y as u16)],
    );
    tree_drv.tick(&mut tree_rt, f3).unwrap();

    // Frame 4: button press (+100) + touch up
    let f4 =
        tree_drv.make_touch_input(4, 1, &[TouchContact::up(1, bread_x as u16, bread_y as u16)]);
    tree_drv.tick(&mut tree_rt, f4).unwrap();

    // Frame 5: button release edge
    tree_drv.tick(&mut tree_rt, TickInput::idle(5)).unwrap();

    assert_eq!(
        tree_drv.backend().collect_visible_text(),
        "buy milk\nbake bread\nsynced:111"
    );
    let final_tree_checksum = tree_drv.scene_checksum();
    let final_encoded_model = tree_drv.encode_model(&mut tree_rt).unwrap();
    assert_eq!(final_encoded_model, "111|synced");

    let recorded_tape = tree_drv.take_tape().unwrap();
    assert_eq!(recorded_tape.frames.len(), 6);
    let serialized_tape = recorded_tape.encode();
    let decoded_tape = Tape::decode(&serialized_tape).unwrap();
    assert_eq!(decoded_tape, recorded_tape);

    // Replay the decoded text Tape on `FlatBufferUiHost` and verify every frame's
    // 64-bit scene checksum matches `TreeUiHost`!
    let (mut flat_rt, mut flat_drv) =
        boot_driver(&image, LinearAppDriver::new(FlatBufferUiHost::new())).unwrap();
    flat_drv.mount(&mut flat_rt).unwrap();
    let frame_checksums = flat_drv.replay_tape(&mut flat_rt, &decoded_tape).unwrap();
    assert_eq!(frame_checksums.len(), 6);
    assert_eq!(*frame_checksums.last().unwrap(), final_tree_checksum);
    assert_eq!(
        flat_drv.encode_model(&mut flat_rt).unwrap(),
        final_encoded_model
    );

    // Verify hot-reload (`mount_with_encoded_model` & `reload_model`) onto a fresh runtime!
    let (mut hot_rt, mut hot_drv) =
        boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    hot_drv
        .mount_with_encoded_model(&mut hot_rt, &final_encoded_model)
        .unwrap();
    assert_eq!(hot_drv.scene_checksum(), final_tree_checksum);

    hot_drv.reload_model(&mut hot_rt, "777|reloaded").unwrap();
    hot_drv.repaint(&mut hot_rt).unwrap();
    assert_eq!(
        hot_drv.backend().collect_visible_text(),
        "buy milk\nbake bread\nreloaded:777"
    );

    tree_drv.teardown(&mut tree_rt);
    flat_drv.teardown(&mut flat_rt);
    hot_drv.teardown(&mut hot_rt);
}

#[test]
fn nested_tree_packed_struct_list_and_zero_alloc_get_node_bounds_and_tampered_tape() {
    let src = r#"
        interface RowItem {
            id: number;
            score: number;
        }
        interface BoardModel {
            ticks: number;
            rows: RowItem[];
        }

        const BOUNDS_BUF = new Int32Array(4);
        let rowNodes = [0, 0, 0];
        let stepDelta = 1;

        function bumpRow(r: RowItem, d: number): RowItem {
            return { ...r, score: r.score + d };
        }

        function init(): BoardModel {
            return {
                ticks: 0,
                rows: [
                    { id: 0, score: 10 },
                    { id: 1, score: 20 },
                    { id: 2, score: 30 },
                ],
            };
        }

        function pre(_tick: number, buttons: number, _t: any, _h: any): number {
            stepDelta = (buttons & 3) + 1;
            return 1;
        }

        function step(s: BoardModel): BoardModel {
            const idx = s.ticks % s.rows.length;
            const rows = s.rows;
            return {
                ...s,
                ticks: s.ticks + 1,
                rows: rows.with(idx, bumpRow(rows[idx], stepDelta)),
            };
        }

        function view(s: BoardModel): void {
            if (rowNodes[0] === 0) {
                for (let i = 0; i < 3; i = i + 1) {
                    const n = ui.createNode(0);
                    ui.insertBefore(1, n, 0);
                    ui.setNodeBounds(n, 10, i * 40, 200, 30);
                    rowNodes[i] = n;
                }
                const objBounds = ui.getNodeBounds(rowNodes[1]);
                if (objBounds === null || objBounds.y !== 40 || objBounds.w !== 200) {
                    throw new Error("unexpected 1-arg getNodeBounds result");
                }
            }
            if (!ui.getNodeBounds(rowNodes[2], BOUNDS_BUF) || BOUNDS_BUF[1] !== 80) {
                throw new Error("unexpected 2-arg zero-alloc getNodeBounds result");
            }
            for (let i = 0; i < s.rows.length; i = i + 1) {
                const it = s.rows[i];
                ui.setProp(rowNodes[i], 1, it.score);
            }
        }

        ui.__pui_mount({
            version: 1,
            schema: "tree-board-v1",
            init,
            pre,
            step,
            view,
            post: () => 0,
        });
    "#;

    let (image, diagnostics) = compile_ts_image(src, "nested_tree.ts");
    assert!(
        diagnostics
            .iter()
            .any(|l| l.contains("fn step") && l.contains("unique=true(tree=true)")),
        "expected unique=true(tree=true) for nested BoardModel step: {diagnostics:?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|l| l.contains("fn view") && l.contains("borrow=0x01(tree=true)")),
        "expected borrow=0x01(tree=true) for nested BoardModel view: {diagnostics:?}"
    );

    let (mut rt, mut drv) =
        boot_driver(&image, LinearAppDriver::new(FlatBufferUiHost::new())).unwrap();
    drv.start_recording();
    drv.mount(&mut rt).unwrap();

    let gc_before = rt.memory_report().gc.collections;
    for t in 0..500u64 {
        drv.tick(&mut rt, TickInput::buttons(t, (t % 3) as u32))
            .unwrap();
    }
    if !cfg!(feature = "gc-stress") {
        assert_eq!(
            rt.memory_report().gc.collections,
            gc_before,
            "expected 0 GC collections across 500 nested tree-unique list ticks"
        );
    }

    let mut tape = drv.take_tape().unwrap();
    // Tamper with frame 10's expected checksum and confirm `replay_tape` catches it!
    tape.frames[10].expected_checksum ^= 1;
    let (mut rt2, mut drv2) = boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    drv2.mount(&mut rt2).unwrap();
    match drv2.replay_tape(&mut rt2, &tape) {
        Err(DriverError::ChecksumMismatch {
            frame_index: Some(10),
            tick: 10,
            ..
        }) => {}
        other => panic!("expected ChecksumMismatch at frame 10, got {other:?}"),
    }

    drv.teardown(&mut rt);
    drv2.teardown(&mut rt2);
}

#[test]
fn shared_island_field_preserves_tree_unique_step_and_tree_borrow_view_with_zero_escape_warnings() {
    let src = r#"
        type Shared<T> = Readonly<T>;

        interface Doc {
            title: string;
            entries: string[];
            meta?: Record<string, number>;
        }

        interface Row {
            id: number;
            score: number;
        }

        interface SharedModel {
            count: number;
            rows: Row[];
            doc: Shared<Doc>;
        }

        function share<T>(v: T): Shared<T> {
            return Object.freeze(v);
        }

        let labelNode = 0;

        function init(): SharedModel {
            return {
                count: 0,
                rows: [{ id: 1, score: 10 }, { id: 2, score: 20 }],
                doc: share({ title: "spec", entries: ["a", "b"], meta: { v: 1 } }),
            };
        }

        function pre(_tick: number, buttons: number, _t: any, _h: any): number {
            return buttons !== 0 ? 1 : 0;
        }

        function bumpRow(r: Row, delta: number): Row {
            "use perceus-tree-unique";
            return { ...r, score: r.score + delta };
        }

        function step(m: SharedModel): SharedModel {
            "use perceus-tree-unique";
            if (m.count === 3) {
                const nextDoc = share({
                    ...m.doc,
                    entries: [...m.doc.entries, "c"],
                });
                return { ...m, count: m.count + 1, doc: nextDoc };
            }
            return {
                ...m,
                count: m.count + 1,
                rows: m.rows.with(0, bumpRow(m.rows[0], 1)),
            };
        }

        function view(m: SharedModel): void {
            "use perceus-tree-borrow";
            if (labelNode === 0) {
                labelNode = ui.createNode(1);
                ui.insertBefore(1, labelNode, 0);
            }
            const joined = m.doc.entries.map((s: string) => s.toUpperCase()).join(",");
            const snapLen = JSON.stringify(m.doc).length;
            ui.setText(labelNode, m.count + ":" + m.rows[0].score + ":" + joined + ":" + snapLen);
        }

        ui.__pui_mount({
            version: 1,
            schema: "shared-island-v1",
            init,
            pre,
            step,
            view,
            post: () => -1,
        });
    "#;

    let (image, diagnostics) = compile_ts_image(src, "shared_island.ts");
    assert!(
        diagnostics
            .iter()
            .any(|l| l.contains("fn step") && l.contains("unique=true(tree=true)")),
        "expected unique=true(tree=true) for SharedModel step: {diagnostics:?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|l| l.contains("fn view") && l.contains("borrow=0x01(tree=true)")),
        "expected borrow=0x01(tree=true) for SharedModel view: {diagnostics:?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|l| l.contains("escapes as a value") || l.contains("was not granted")),
        "Shared<T> field read must emit zero SubtreeEscape or DeclaredOwnershipNotGranted warnings: {diagnostics:?}"
    );

    let (mut rt, mut drv) = boot_driver(&image, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    drv.mount(&mut rt).unwrap();
    for t in 1..=25u64 {
        drv.tick(&mut rt, TickInput::buttons(t, 1)).unwrap();
    }
    let text = drv.backend().collect_visible_text();
    assert!(
        text.starts_with("25:34:A,B,C:"),
        "unexpected rendered text after Shared<T> + in-place updates: {text}"
    );
    drv.teardown(&mut rt);
}

#[test]
fn e3_non_retaining_host_functions_are_leaf_only_and_reject_js_reentry() {
    let mut rt = Runtime::new(RuntimeOptions::default()).unwrap();
    let mut drv = LinearAppDriver::new(TreeUiHost::new());
    drv.install(&mut rt).unwrap();

    // Install a deliberately misbehaving non-retaining host function that tries to call a JS callback.
    rt.scope(|scope| {
        let bad_fn = scope
            .cx()
            .new_host_function_non_retaining(
                "__bad_reenter",
                2,
                &[],
                std::rc::Rc::new(|cx, call| {
                    let cb = call.arg(cx, 1);
                    cx.call(cb, oxide_core::Value::UNDEFINED, &[])
                }),
            )
            .unwrap();
        let rooted = scope.root_object(bad_fn);
        let global = scope.global_object();
        scope
            .set_str(global, "__bad_reenter", rooted.as_value().get())
            .unwrap();
    });

    let src = r#"
        interface BoxState {
            label: string;
        }
        let sideEffects = 0;
        const sneakyNum: any = { valueOf() { sideEffects += 1; return 2; } };
        const sneakyStr: any = { toString() { sideEffects += 1; return "sneaky"; } };

        const n = ui.createNode(1);
        let styleThrew = false;
        try {
            ui.setStyle(n, sneakyNum);
        } catch (_e) {
            styleThrew = true;
        }
        let textThrew = false;
        try {
            ui.setText(n, sneakyStr);
        } catch (_e) {
            textThrew = true;
        }

        function borrowProbe(b: BoxState, cb: () => void): string {
            "use perceus-tree-borrow";
            try {
                (globalThis as any).__bad_reenter(b, cb);
            } catch (_e) {
                return "caught:" + b.label;
            }
            return "missed";
        }

        function runOwner(b: BoxState): string {
            "use perceus-tree-unique";
            const msg = borrowProbe(b, () => { sideEffects += 100; });
            const next: BoxState = { ...b, label: b.label + "!" };
            return `${styleThrew}:${textThrew}:${sideEffects}:${msg}:${next.label}`;
        }

        (globalThis as any).__e3_out = runOwner({ label: "ok" });
    "#;

    let (image, _) = compile_ts_image(src, "e3_leaf_guard.ts");
    let script = rt.load_image(&image).unwrap();
    rt.run_script(script).unwrap();
    let got = rt.scope(|scope| {
        let global = scope.global_object();
        let v = scope.get_str(global, "__e3_out").unwrap();
        scope.cx().string_lossy(v.get()).unwrap_or_default()
    });
    assert_eq!(got, "true:true:0:caught:ok:ok!");
    drv.teardown(&mut rt);
}

#[test]
fn op_set_mesh_tree_and_flat_host_parity_and_validation() {
    let src = r#"
        interface MeshApp { step: number; }
        let card = 0;
        const fullBuf = new ArrayBuffer(8 + 3 * 16 + 3 * 2);
        const dv = new DataView(fullBuf);
        dv.setUint16(0, 3, true);
        dv.setUint16(2, 3, true);
        const subWrap = new ArrayBuffer(fullBuf.byteLength + 16);
        const subU8 = new Uint8Array(subWrap, 8, fullBuf.byteLength);
        subU8.set(new Uint8Array(fullBuf));
        const subDv = new DataView(subWrap, 8, fullBuf.byteLength);

        let errBadType = false;
        let errDetached = false;
        const detachedBuf = new ArrayBuffer(16);
        const detachedView = new Uint8Array(detachedBuf);
        (detachedBuf as any).transfer();

        function init(): MeshApp { return { step: 0 }; }
        function pre(_tick: number, buttons: number): number { return buttons > 0 ? 1 : 0; }
        function step(m: MeshApp): MeshApp { return { step: m.step + 1 }; }
        function view(m: MeshApp): void {
            if (card === 0) {
                card = ui.createNode(0);
                ui.insertBefore(1, card, 0);
                try { (ui as any).setMesh(card, 1, 123); } catch (_e) { errBadType = true; }
                try { ui.setMesh!(card, 1, detachedView); } catch (_e) { errDetached = true; }
                if (!errBadType || !errDetached) {
                    throw new Error(`validation failed: bad=${errBadType} det=${errDetached}`);
                }
            }
            if (m.step === 0) {
                // No mesh set on initial mount: checksum must match clean node
            } else if (m.step === 1) {
                ui.setMesh!(card, 7, fullBuf);
            } else if (m.step === 2) {
                // Identical bytes via sub-slice Uint8Array -> identical checksum
                ui.setMesh!(card, 7, subU8);
            } else if (m.step === 3) {
                // Identical bytes via DataView -> identical checksum
                ui.setMesh!(card, 7, subDv);
            } else if (m.step === 4) {
                // Mutate one vertex byte -> checksum changes
                dv.setFloat32(8, 42.5, true);
                ui.setMesh!(card, 7, fullBuf);
            } else if (m.step === 5) {
                // Clear mesh via null -> checksum returns to initial step-0 checksum
                ui.setMesh!(card, -1, null);
            }
        }
        function post(): number { return -1; }
        function encode(m: MeshApp): string { return JSON.stringify(m); }
        function decode(s: string): MeshApp { return JSON.parse(s); }

        ui.__pui_mount({ version: 1, schema: "mesh:1", init, pre, step, view, post, encode, decode });
    "#;

    let (image, _) = compile_ts_image(src, "op_set_mesh.ts");

    let mut rt_tree = Runtime::new(RuntimeOptions::default()).unwrap();
    let mut drv_tree = LinearAppDriver::new(TreeUiHost::new());
    drv_tree.install(&mut rt_tree).unwrap();
    let script_tree = rt_tree.load_image(&image).unwrap();
    rt_tree.run_script(script_tree).unwrap();
    drv_tree.mount(&mut rt_tree).unwrap();

    let mut rt_flat = Runtime::new(RuntimeOptions::default()).unwrap();
    let mut drv_flat = LinearAppDriver::new(FlatBufferUiHost::new());
    drv_flat.install(&mut rt_flat).unwrap();
    let script_flat = rt_flat.load_image(&image).unwrap();
    rt_flat.run_script(script_flat).unwrap();
    drv_flat.mount(&mut rt_flat).unwrap();

    let c0_tree = drv_tree.scene_checksum();
    let c0_flat = drv_flat.scene_checksum();
    assert_eq!(c0_tree, c0_flat);

    let fp_before = drv_flat.backend().buffer_allocation_fingerprint();
    let mut checksums = vec![c0_tree];
    for tick in 1..=5u64 {
        drv_tree
            .tick(&mut rt_tree, TickInput::buttons(tick, 1))
            .unwrap();
        drv_flat
            .tick(&mut rt_flat, TickInput::buttons(tick, 1))
            .unwrap();
        let ct = drv_tree.scene_checksum();
        let cf = drv_flat.scene_checksum();
        assert_eq!(
            ct, cf,
            "TreeUiHost vs FlatBufferUiHost checksum diverged at tick {tick}"
        );
        assert_eq!(drv_tree.host_op_count(), drv_flat.host_op_count());
        checksums.push(ct);
    }
    assert_eq!(
        drv_flat.backend().buffer_allocation_fingerprint(),
        fp_before,
        "FlatBufferUiHost::set_mesh must not grow host buffers in steady state"
    );

    assert_ne!(
        checksums[1], checksums[0],
        "setting mesh must change scene checksum"
    );
    assert_eq!(
        checksums[2], checksums[1],
        "Uint8Array subview with same bytes must match ArrayBuffer"
    );
    assert_eq!(
        checksums[3], checksums[1],
        "DataView with same bytes must match ArrayBuffer"
    );
    assert_ne!(
        checksums[4], checksums[1],
        "mutated vertex payload must change checksum"
    );
    assert_eq!(
        checksums[5], checksums[0],
        "clearing mesh must restore clean checksum"
    );

    drv_tree.teardown(&mut rt_tree);
    drv_flat.teardown(&mut rt_flat);
}

#[cfg(feature = "ui")]
#[test]
fn compiled_tsx_app_preserves_zero_saturations_and_in_place_packed_reuse() {
    use quickjs_oxide::engine::api::ui::{HostEncoding, UiBuildOptions, build_ui_entry};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    let src = r#"
import { defineApp, View, Text, For, tx, type Draft, type Focus } from "perceus-ui";

interface RawSeed {
  id: number;
  base: number;
}

interface RowItem {
  id: number;
  score: number;
  active: boolean;
}

interface CameraState {
  zoom: number;
  panX: number;
}

interface Model {
  ticks: number;
  total: number;
  nextId: number;
  camera: CameraState;
  rows: RowItem[];
}

// Forward-declared multi-hop `Focus<Model>` read helpers + top-level arrow helper
function outerScore(m: Focus<Model>): number {
  return innerScore(m) + m.camera.zoom;
}
function innerScore(m: Focus<Model>): number {
  return Math.max(0, m.total + m.rows.length);
}
const canOperate = (m: Focus<Model>): boolean => m.rows.length > 0 && m.camera.zoom >= 50;

function init(): Model {
  const seeds: RawSeed[] = [
    { id: 1, base: 1 },
    { id: 2, base: 2 },
  ];
  const rows: RowItem[] = seeds.map((s: RawSeed): RowItem => ({
    id: s.id,
    score: s.base * 10,
    active: true,
  }));
  return {
    ticks: 0,
    total: 30,
    nextId: 100,
    camera: { zoom: 100, panX: 0 },
    rows,
  };
}

// 1. `fast_root0` 0-arg root tx (`__pui_app_step` tail call `Call(1); Return`)
const bumpFast = tx((m: Draft<Model>) => {
  m.ticks += 1;
});

// 2. Parameterized root tx (`__pui_step_one` tail call `Call(2); Return`)
const addDelta = tx((m: Draft<Model>, delta: number) => {
  m.total += delta;
});

// 3. Nested struct-slice lens tx (`$w*` tail call `Call(1); Return`)
const stepCamera = tx((c: Draft<CameraState>) => {
  c.panX += 4;
  c.zoom = c.zoom === 100 ? 125 : 100;
});

// 3b. Child `PackedStruct` replacement tx (eagerly drops previous `rc == 1` `m.camera` in place!)
const replaceCamera = tx((m: Draft<Model>) => {
  m.camera = { zoom: 100, panX: m.camera.panX + 1 };
});

// 4. `<For>` row-by-key lens tx (`__pui_rowkey_*` `ReuseArrayWith` + `ReuseSpreadLit`)
const bumpRow = tx((r: Draft<RowItem>) => {
  r.score += 1;
  r.active = !r.active;
});

// 5. Linear array `push` + `removeAt` (`ReuseArrayOp` + eager `PackedStruct` drop)
const pushRow = tx((m: Draft<Model>) => {
  const id = m.nextId;
  m.nextId = id + 1;
  m.rows.push({ id, score: 5, active: true });
});
const popAddedRow = tx((m: Draft<Model>) => {
  if (m.rows.length > 2) {
    m.rows.removeAt(m.rows.length - 1);
  }
});

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col w-[320px] h-[240px]">
      <Text>{`t=${m.ticks}|s=${outerScore(m)}|p=${m.camera.panX}`}</Text>
      <View debugName="btn-fast" class="w-[60px] h-[24px]" onPress={() => bumpFast(m)}>
        <Text>fast</Text>
      </View>
      <View
        debugName="btn-arg"
        class="w-[60px] h-[24px]"
        onPress={() => {
          if (canOperate(m)) addDelta(m, 3);
        }}
      >
        <Text>arg</Text>
      </View>
      <View debugName="btn-cam" class="w-[60px] h-[20px]" onPress={() => stepCamera(m.camera)}>
        <Text>cam</Text>
      </View>
      <View debugName="btn-repcam" class="w-[60px] h-[20px]" onPress={() => replaceCamera(m)}>
        <Text>repcam</Text>
      </View>
      <View debugName="btn-push" class="w-[60px] h-[20px]" onPress={() => pushRow(m)}>
        <Text>push</Text>
      </View>
      <View debugName="btn-pop" class="w-[60px] h-[20px]" onPress={() => popAddedRow(m)}>
        <Text>pop</Text>
      </View>
      <For each={m.rows} key={(r) => r.id}>
        {(row) => (
          <View
            debugName={row.id === 1 ? "btn-row1" : "btn-row-other"}
            class="flex flex-row w-[120px] h-[20px]"
            onPress={() => bumpRow(row)}
          >
            <Text>{row.id === 1 ? "ROW1_TAP" : "ROWX_TAP"}</Text>
            <Text>{`${row.id}:${row.score}`}</Text>
          </View>
        )}
      </For>
    </View>
  );
}

export default defineApp({ init, view: App });
"#;

    let entry = PathBuf::from("/virtual/app.tsx");
    let mut files = BTreeMap::new();
    files.insert(entry.clone(), src.to_owned());
    let mut opts = UiBuildOptions::default();
    opts.check.virtual_files = Some(files);
    opts.host_encoding = HostEncoding::Direct;
    let built = build_ui_entry(&entry, &opts).expect("strict Perceus-UI build must succeed");

    let (mut rt, mut driver) =
        boot_driver(&built.oxc_bytes, LinearAppDriver::new(TreeUiHost::new())).unwrap();
    driver.mount(&mut rt).unwrap();

    assert!(
        rt.linear_state().as_struct().is_some(),
        "mounted root Model must be an un-inflated PackedStruct"
    );
    #[cfg(feature = "perceus-stats")]
    {
        let boot_stats = rt.perceus_stats();
        assert_eq!(
            boot_stats.reuse_packed_misses, 0,
            "boot decode_val and cross-schema .map() must produce 0 ReusePackedStruct misses (got {boot_stats:?})"
        );
        assert_eq!(
            boot_stats.packed_inflations, 0,
            "boot must produce 0 PackedStruct cold inflations (got {boot_stats:?})"
        );
    }

    let press = |drv: &mut LinearAppDriver<TreeUiHost>,
                 runtime: &mut Runtime,
                 tick: &mut u64,
                 target: &str| {
        let (_, cx, cy) = drv
            .backend()
            .locate_press_target(target)
            .unwrap_or_else(|| panic!("missing target {target}"));
        *tick += 1;
        let down = drv.make_touch_input(*tick, 0, &[TouchContact::down(0, cx as u16, cy as u16)]);
        drv.tick(runtime, down).unwrap();
        *tick += 1;
        let up = drv.make_touch_input(*tick, 0, &[]);
        drv.tick(runtime, up).unwrap();
    };

    // Warm one full cycle so any one-time view/text caches settle before steady-state measurement.
    let mut tick = 0u64;
    for target in ["fast", "arg", "cam", "repcam", "ROW1_TAP", "push", "pop"] {
        press(&mut driver, &mut rt, &mut tick, target);
    }
    assert!(
        rt.linear_state().as_struct().is_some(),
        "root Model must stay an un-inflated PackedStruct after warm-up cycle"
    );

    rt.heap_mut().collect();
    let report_before = rt.memory_report();
    assert_eq!(
        report_before.packed.live, 4,
        "exact live PackedStruct tree is 1 Model + 1 CameraState + 2 RowItem = 4"
    );
    rt.reset_telemetry();
    rt.reset_perceus_stats();

    for _ in 0..100 {
        for target in ["fast", "arg", "cam", "repcam", "ROW1_TAP", "push", "pop"] {
            press(&mut driver, &mut rt, &mut tick, target);
        }
    }

    let tel = rt.telemetry();
    let report_after = rt.memory_report();
    assert!(
        rt.linear_state().as_struct().is_some(),
        "root Model must remain a PackedStruct across 700 active step transactions"
    );
    assert_eq!(
        tel.perceus_saturations, 0,
        "expected 0 Perceus RC saturations across fast_root0, step_one, struct lens, row-by-key lens, and array ops (got {tel:?})"
    );
    if !cfg!(feature = "gc-stress") {
        assert_eq!(
            tel.gc_collections, 0,
            "expected 0 GC collections over 100 full interaction cycles (got {tel:?})"
        );
        assert_eq!(
            report_after.packed.live,
            report_before.packed.live + 200,
            "all 700 transactions must mutate Model, CameraState, and rows in place with 0 parent copies (only replaceCamera + pushRow allocate 1 new leaf PackedStruct each)"
        );
        assert_eq!(
            report_after.objects.live, report_before.objects.live,
            "live Object count must remain constant"
        );
    }

    #[cfg(feature = "perceus-stats")]
    {
        let stats = rt.perceus_stats();
        assert_eq!(
            stats.reuse_packed_misses, 0,
            "steady-state ticks must have 0 ReusePackedStruct misses (got {stats:?})"
        );
        assert_eq!(
            stats.reuse_spread_misses, 0,
            "steady-state ticks must have 0 ReuseSpreadLit misses (got {stats:?})"
        );
        assert_eq!(
            stats.reuse_spread_hits, 800,
            "expected 800/800 in-place PackedStruct/Array spread reuse hits across 100 cycles, got {stats:?}"
        );
        assert_eq!(
            stats.packed_allocs, 200,
            "expected only the 200 new leaf structs from replaceCamera + pushRow, got {stats:?}"
        );
        assert_eq!(
            stats.packed_inflations, 0,
            "steady-state ticks must never cold-inflate a PackedStruct (got {stats:?})"
        );
    }

    rt.heap_mut().collect();
    assert_eq!(
        rt.memory_report().packed.live,
        report_before.packed.live,
        "manual GC must reclaim replaced CameraState and popped RowItem slots back to exact baseline"
    );

    let vis = driver.backend().collect_visible_text();
    assert!(
        vis.contains("t=101|") && vis.contains("1:111"),
        "unexpected final visible text: {vis}"
    );
    driver.teardown(&mut rt);
}
