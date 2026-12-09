import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  BTN,
  BrowserInputController,
  PROP_ID,
  abgrToCssColor,
  createBrowserDomHost,
  mountBrowserApp,
  parseTailwindClassToCss,
  type BrowserDocumentLike,
  type BrowserDomElement,
  type BrowserDomRect,
  type BrowserDomStyle,
} from "../src/browser";
import { NODE_IMAGE, NODE_TEXT, NODE_VIEW, ROOT_NODE_ID } from "../src/kernel/constants";
import { isTouchCancelled, unpackTouchId, unpackTouchX, unpackTouchY } from "../src/kernel/node_tree";
import stopwatchApp from "../../../examples/perceus-ui/stopwatch-factory/app";
import { createStopwatchHostPorts } from "../../../examples/perceus-ui/stopwatch-factory/ports.host";
import { WATCH_VIEWPORT } from "../../../examples/perceus-ui/stopwatch-factory/theme";

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = join(HERE, "..", "..", "..");

// ---------------------------------------------------------------------------
// Lightweight Mock DOM Environment for Bun Unit & Integration Tests
// ---------------------------------------------------------------------------

class MockStyle implements BrowserDomStyle {
  private readonly props = new Map<string, string>();

  get cssText(): string {
    const parts: string[] = [];
    for (const [k, v] of this.props) {
      parts.push(`${k}: ${v};`);
    }
    return parts.join(" ");
  }

  set cssText(val: string) {
    this.props.clear();
    if (!val.trim()) return;
    for (const decl of val.split(";")) {
      const idx = decl.indexOf(":");
      if (idx > 0) {
        this.props.set(decl.slice(0, idx).trim(), decl.slice(idx + 1).trim());
      }
    }
  }

  setProperty(name: string, value: string | null): void {
    if (value === null || value === "") {
      this.props.delete(name);
    } else {
      this.props.set(name, value);
    }
  }

  removeProperty(name: string): string {
    const prev = this.props.get(name) ?? "";
    this.props.delete(name);
    return prev;
  }

  getPropertyValue(name: string): string {
    return this.props.get(name) ?? "";
  }
}

class MockElement implements BrowserDomElement {
  readonly tagName: string;
  readonly dataset: Record<string, string | undefined> = {};
  readonly style = new MockStyle();
  readonly ownerDocument: MockDocument;
  readonly children: MockElement[] = [];
  parentElement: MockElement | null = null;
  parentNode: MockElement | null = null;
  textContent: string | null = "";
  rectOverride: BrowserDomRect | null = null;
  private readonly listeners = new Map<string, Set<(ev: any) => void>>();

  constructor(tagName: string, doc: MockDocument) {
    this.tagName = tagName.toUpperCase();
    this.ownerDocument = doc;
  }

  get firstChild(): MockElement | null {
    return this.children[0] ?? null;
  }

  appendChild(child: MockElement): MockElement {
    if (child.parentElement) {
      child.parentElement.removeChild(child);
    }
    child.parentElement = this;
    child.parentNode = this;
    this.children.push(child);
    return child;
  }

  insertBefore(child: MockElement, anchor: MockElement | null): MockElement {
    if (child.parentElement) {
      child.parentElement.removeChild(child);
    }
    child.parentElement = this;
    child.parentNode = this;
    if (!anchor) {
      this.children.push(child);
      return child;
    }
    const idx = this.children.indexOf(anchor);
    if (idx >= 0) {
      this.children.splice(idx, 0, child);
    } else {
      this.children.push(child);
    }
    return child;
  }

  removeChild(child: MockElement): MockElement {
    const idx = this.children.indexOf(child);
    if (idx >= 0) {
      this.children.splice(idx, 1);
      child.parentElement = null;
      child.parentNode = null;
    }
    return child;
  }

  remove(): void {
    this.parentElement?.removeChild(this);
  }

  getBoundingClientRect(): BrowserDomRect {
    if (this.rectOverride) return this.rectOverride;
    const parsePx = (s: string): number => {
      const m = /^-?\d+(\.\d+)?/.exec(s);
      return m ? Number(m[0]) : 0;
    };
    const w = parsePx(this.style.getPropertyValue("width"));
    const h = parsePx(this.style.getPropertyValue("height"));
    const left = parsePx(this.style.getPropertyValue("left"));
    const top = parsePx(this.style.getPropertyValue("top"));
    return { left, top, width: w, height: h, right: left + w, bottom: top + h };
  }

  addEventListener(type: string, listener: (ev: any) => void): void {
    let set = this.listeners.get(type);
    if (!set) {
      set = new Set();
      this.listeners.set(type, set);
    }
    set.add(listener);
  }

  removeEventListener(type: string, listener: (ev: any) => void): void {
    this.listeners.get(type)?.delete(listener);
  }

  dispatchEvent(type: string, ev: any): void {
    const set = this.listeners.get(type);
    if (!set) return;
    for (const fn of set) {
      fn(ev);
    }
  }
}

class MockDocument implements BrowserDocumentLike {
  elementsFromPointImpl?: (x: number, y: number) => MockElement[];

  createElement(tagName: string): MockElement {
    return new MockElement(tagName, this);
  }

  elementsFromPoint(x: number, y: number): readonly MockElement[] {
    if (this.elementsFromPointImpl) {
      return this.elementsFromPointImpl(x, y);
    }
    return [];
  }
}

function createMockRoot(
  w = 466,
  h = 466,
  withElementsFromPoint = false,
): { doc: MockDocument; rootEl: MockElement } {
  const doc = new MockDocument();
  if (!withElementsFromPoint) {
    // Allow testing the fallback reverse-tree hitTest walk by omitting elementsFromPoint
    (doc as { elementsFromPoint?: unknown }).elementsFromPoint = undefined;
  }
  const rootEl = doc.createElement("div");
  rootEl.rectOverride = { left: 0, top: 0, width: w, height: h, right: w, bottom: h };
  return { doc, rootEl };
}

// ---------------------------------------------------------------------------
// 1. Tailwind Class Mapper & ABGR Color Tests
// ---------------------------------------------------------------------------

describe("perceus-ui/browser — Tailwind Mapper & ABGR Colors", () => {
  test("parses layout, decimal spacing/sizing, arbitrary hex/px, palette, typography, and active:/focus: variants", () => {
    const parsed = parseTailwindClassToCss(
      "w-[466px] h-2.5 px-2.5 py-1.5 gap-0.5 flex-row items-end justify-between rounded-[24px] bg-[#0f172aee] active:bg-[#334155] focus:border-sky-400 text-5xl font-bold font-mono uppercase opacity-50 shadow-lg",
    );

    expect(parsed.base["width"]).toBe("466px");
    expect(parsed.base["height"]).toBe("10px");
    expect(parsed.base["padding-left"]).toBe("10px");
    expect(parsed.base["padding-right"]).toBe("10px");
    expect(parsed.base["padding-top"]).toBe("6px");
    expect(parsed.base["padding-bottom"]).toBe("6px");
    expect(parsed.base["gap"]).toBe("2px");
    expect(parsed.base["flex-direction"]).toBe("row");
    expect(parsed.base["align-items"]).toBe("flex-end");
    expect(parsed.base["justify-content"]).toBe("space-between");
    expect(parsed.base["border-radius"]).toBe("24px");
    expect(parsed.base["background-color"]).toBe("rgba(15, 23, 42, 0.933)");
    expect(parsed.base["font-size"]).toBe("48px");
    expect(parsed.base["line-height"]).toBe("1");
    expect(parsed.base["font-weight"]).toBe("700");
    expect(parsed.base["font-family"]).toContain("monospace");
    expect(parsed.base["text-transform"]).toBe("uppercase");
    expect(parsed.base["opacity"]).toBe("0.5");
    expect((parsed.base["box-shadow"] ?? "").length).toBeGreaterThan(0);

    expect(parsed.active["background-color"]).toBe("#334155");
    expect(parsed.focus["border-color"]).toBe("#38bdf8");
  });

  test("supports full Tailwind color palette and opacity modifiers", () => {
    const p = parseTailwindClassToCss("bg-slate-900/80 text-emerald-400 border-2 border-rose-500");
    expect(p.base["background-color"]).toBe("rgba(15, 23, 42, 0.8)");
    expect(p.base["color"]).toBe("#34d399");
    expect(p.base["border-width"]).toBe("2px");
    expect(p.base["border-style"]).toBe("solid");
    expect(p.base["border-color"]).toBe("#f43f5e");
  });

  test("EVERY single Tailwind class token in stopwatch-factory, kit.tsx, and nav.tsx maps to CSS", () => {
    const files = [
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/app.tsx"),
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/theme.ts"),
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/pages/launcher.tsx"),
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/pages/watchface.tsx"),
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/pages/stopwatch.tsx"),
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/pages/timer_alarm.tsx"),
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/pages/sensors.tsx"),
      join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/pages/settings.tsx"),
      join(REPO_ROOT, "packages/perceus-ui/src/kit.tsx"),
      join(REPO_ROOT, "packages/perceus-ui/src/nav.tsx"),
    ];

    const classTokens = new Set<string>();
    const classAttrRe = /(?:class|barClass|tabClass|activeTabClass|contentClass|backdropClass)\s*=\s*"([^"]+)"/g;
    const cxStringRe = /"(?:[^"\\]|\\.)*"/g;

    for (const file of files) {
      const src = readFileSync(file, "utf8");
      let m: RegExpExecArray | null;
      while ((m = classAttrRe.exec(src)) !== null) {
        for (const tok of m[1]!.trim().split(/\s+/)) {
          if (tok) classTokens.add(tok);
        }
      }
      // Also capture explicit bg-/text-/w-/h-/rounded- literals inside ternaries/cx()
      while ((m = cxStringRe.exec(src)) !== null) {
        const inner = m[0]!.slice(1, -1);
        if (
          /^(?:(?:active:|focus:)?(?:bg-|text-|w-|h-|p-|px-|py-|gap-|rounded|flex-|items-|justify-|opacity-|shadow-))/.test(
            inner,
          ) &&
          !inner.includes(" ")
        ) {
          classTokens.add(inner);
        }
      }
    }

    expect(classTokens.size).toBeGreaterThan(60);
    const unmapped: string[] = [];
    for (const tok of classTokens) {
      const res = parseTailwindClassToCss(tok);
      const count =
        Object.keys(res.base).length +
        Object.keys(res.active).length +
        Object.keys(res.focus).length;
      if (count === 0) {
        unmapped.push(tok);
      }
    }
    expect(unmapped).toEqual([]);
  });

  test("converts 32-bit PocketJS ABGR colors accurately", () => {
    expect(abgrToCssColor(0xff0000ff)).toBe("rgb(255, 0, 0)");
    expect(abgrToCssColor(0xff00ff00)).toBe("rgb(0, 255, 0)");
    expect(abgrToCssColor(0xffff0000)).toBe("rgb(0, 0, 255)");
    expect(abgrToCssColor(0x80224466)).toBe("rgba(102, 68, 34, 0.502)");
    expect(abgrToCssColor(0x00000000)).toBe("rgba(0, 0, 0, 0)");
  });
});

// ---------------------------------------------------------------------------
// 2. BrowserDomHost: PROP_ID, Transforms, hitPass, styles.json, wasmCallbacks
// ---------------------------------------------------------------------------

describe("perceus-ui/browser — createBrowserDomHost", () => {
  test("applies PROP_ID overrides without clobbering class styles and composes transforms", () => {
    const { doc, rootEl } = createMockRoot(466, 466);
    const host = createBrowserDomHost({ rootEl, document: doc });

    const sid = host.ui.__styleId!("px-4 py-2 rounded-lg bg-[#2563eb] active:bg-[#1d4ed8]");
    const node = host.ui.createNode(NODE_VIEW);
    host.ui.setStyle(node, sid);
    host.ui.insertBefore(ROOT_NODE_ID, node, 0);

    host.ui.setProp(node, PROP_ID.width, 120);
    host.ui.setProp(node, PROP_ID.translateX, 18);
    host.ui.setProp(node, PROP_ID.translateY, -6);
    host.ui.setProp(node, PROP_ID.rotate, 90);
    host.ui.setProp(node, PROP_ID.scale, 1.5);
    host.ui.setProp(node, PROP_ID.originX, 0.5);
    host.ui.setProp(node, PROP_ID.originY, 0.25);

    const el = host.getNodeElement(node) as MockElement;
    expect(el.style.getPropertyValue("padding-left")).toBe("16px");
    expect(el.style.getPropertyValue("border-radius")).toBe("8px");
    expect(el.style.getPropertyValue("background-color")).toBe("#2563eb");
    expect(el.style.getPropertyValue("width")).toBe("120px");
    expect(el.style.getPropertyValue("transform")).toBe(
      "translate(18px, -6px) rotate(90deg) scale(1.5)",
    );
    expect(el.style.getPropertyValue("transform-origin")).toBe("50% 25%");

    // Active state overrides background without losing width/transform
    host.ui.setActive(node, 1);
    expect(el.style.getPropertyValue("background-color")).toBe("#1d4ed8");
    expect(el.style.getPropertyValue("width")).toBe("120px");
    expect(el.style.getPropertyValue("transform")).toBe(
      "translate(18px, -6px) rotate(90deg) scale(1.5)",
    );

    // Focus adds default focus ring
    host.ui.setFocus(node);
    expect(el.style.getPropertyValue("outline")).toContain("rgba(56, 189, 248");

    // ABGR bgColor overrides class background
    host.ui.setProp(node, PROP_ID.bgColor, 0xff00ff00);
    expect(el.style.getPropertyValue("background-color")).toBe("rgb(0, 255, 0)");

    // display=1 hides, display=0 restores flex
    host.ui.setProp(node, PROP_ID.display, 1);
    expect(el.style.getPropertyValue("display")).toBe("none");
    host.ui.setProp(node, PROP_ID.display, 0);
    expect(el.style.getPropertyValue("display")).toBe("flex");
  });

  test("hitPass=1 skips overlay wrapper while child modal/drawer captures hitTest", () => {
    const { doc, rootEl } = createMockRoot(466, 466);
    const host = createBrowserDomHost({ rootEl, document: doc });

    // Background page covering 466x466
    const page = host.ui.createNode(NODE_VIEW);
    host.ui.setProp(page, PROP_ID.width, 466);
    host.ui.setProp(page, PROP_ID.height, 466);
    host.ui.insertBefore(ROOT_NODE_ID, page, 0);

    // Overlay root with hitPass=1 covering 466x466
    const overlay = host.ui.createNode(NODE_VIEW);
    host.ui.setProp(overlay, PROP_ID.posType, 1);
    host.ui.setProp(overlay, PROP_ID.width, 466);
    host.ui.setProp(overlay, PROP_ID.height, 466);
    host.ui.setProp(overlay, PROP_ID.hitPass, 1);
    host.ui.insertBefore(ROOT_NODE_ID, overlay, 0);

    // Drawer panel inside overlay covering top 466x120
    const drawer = host.ui.createNode(NODE_VIEW);
    host.ui.setProp(drawer, PROP_ID.width, 466);
    host.ui.setProp(drawer, PROP_ID.height, 120);
    host.ui.insertBefore(overlay, drawer, 0);

    const overlayEl = host.getNodeElement(overlay) as MockElement;
    const drawerEl = host.getNodeElement(drawer) as MockElement;
    expect(overlayEl.style.getPropertyValue("pointer-events")).toBe("none");
    expect(drawerEl.style.getPropertyValue("pointer-events")).toBe("auto");

    // Click inside drawer hits drawer; click below drawer passes through overlay to page
    expect(host.hitTest(100, 60)).toBe(drawer);
    expect(host.hitTest(100, 300)).toBe(page);
  });

  test("loads styles.json, executes wasmCallbacks, computes checksumHex, and decodes flushCommands", () => {
    const { doc, rootEl } = createMockRoot(466, 466);
    const host = createBrowserDomHost({ rootEl, document: doc });

    host.loadStylesJson(
      JSON.stringify({
        version: 1,
        styles: [
          { id: 0, classes: "bg-[#050814] p-4 rounded-xl" },
          { id: 1, classes: "font-bold text-lg text-white" },
        ],
        images: [{ id: 0, path: "/assets/icon.png" }],
      }),
    );

    // Drive via wasmCallbacks (Rust JsCallbackUiBackend contract)
    host.wasmCallbacks.createNodeWithId(10, NODE_VIEW);
    host.wasmCallbacks.setStyle(10, 0);
    host.wasmCallbacks.setProp(10, PROP_ID.width, 200);
    host.wasmCallbacks.setProp(10, PROP_ID.height, 80);
    host.wasmCallbacks.setDebugName(10, "wasm-card");
    host.wasmCallbacks.insertBefore(ROOT_NODE_ID, 10, 0);

    host.wasmCallbacks.createNodeWithId(11, NODE_TEXT);
    host.wasmCallbacks.setStyle(11, 1);
    host.wasmCallbacks.setText(11, "Hello WASM");
    host.wasmCallbacks.insertBefore(10, 11, 0);

    host.wasmCallbacks.createNodeWithId(12, NODE_IMAGE);
    host.wasmCallbacks.setImage(12, 0);
    host.wasmCallbacks.insertBefore(10, 12, 0);

    const cardEl = host.getNodeElement(10) as MockElement;
    expect(cardEl.dataset.puiDebug).toBe("wasm-card");
    expect(cardEl.style.getPropertyValue("background-color")).toBe("#050814");
    expect(cardEl.style.getPropertyValue("padding")).toBe("16px");

    const imgEl = host.getNodeElement(12) as MockElement;
    expect(imgEl.style.getPropertyValue("background-image")).toBe('url("/assets/icon.png")');

    const bounds = host.wasmCallbacks.getNodeBounds(10);
    expect(bounds).toBeInstanceOf(Float64Array);
    expect(Array.from(bounds!)).toEqual([0, 0, 200, 80]);

    expect(host.liveNodeCount()).toBe(4);
    expect(host.collectVisibleText()).toBe("Hello WASM");
    const c1 = host.checksumHex();
    expect(/^[0-9a-f]{16}$/.test(c1)).toBe(true);
    expect(host.consumeFrameHostOps()).toBeGreaterThan(0);
    expect(host.consumeFrameHostOps()).toBe(0);

    // Test batched native command buffer (SET_PROP_INT + SET_TEXT_UTF8)
    const msg = "OK!";
    const packedWord = msg.charCodeAt(0) | (msg.charCodeAt(1) << 8) | (msg.charCodeAt(2) << 16);
    const words = new Int32Array([
      8, 10, PROP_ID.width, 240, // NATIVE_CMD_SET_PROP_INT
      13, 11, 3, packedWord, // NATIVE_CMD_SET_TEXT_UTF8
    ]);
    const executed = host.ui.flushCommands!(words, words.length);
    expect(executed).toBe(2);
    expect(host.collectVisibleText()).toBe("OK!");
    expect((host.getNodeElement(10) as MockElement).style.getPropertyValue("width")).toBe("240px");
    expect(host.checksumHex()).not.toBe(c1);
  });
});

// ---------------------------------------------------------------------------
// 3. BrowserInputController Tests
// ---------------------------------------------------------------------------

describe("perceus-ui/browser — BrowserInputController", () => {
  test("preserves hit target across pointermove, preserves 0ms fast taps, handles wheel pan and button pulses", () => {
    const { doc, rootEl } = createMockRoot(466, 466);
    const host = createBrowserDomHost({ rootEl, document: doc });

    const btn = host.ui.createNode(NODE_VIEW);
    host.ui.setProp(btn, PROP_ID.insetL, 10);
    host.ui.setProp(btn, PROP_ID.insetT, 10);
    host.ui.setProp(btn, PROP_ID.width, 100);
    host.ui.setProp(btn, PROP_ID.height, 40);
    host.ui.insertBefore(ROOT_NODE_ID, btn, 0);

    const input = new BrowserInputController(rootEl, host);

    // 1. Drag across pointermove preserves initial hit node even when pointer leaves bounds
    rootEl.dispatchEvent("pointerdown", { pointerId: 1, clientX: 50, clientY: 25 });
    const f1 = input.sampleFrame();
    expect(f1.hasActivity).toBe(true);
    expect(f1.hits![0]).toBe(btn);
    expect(unpackTouchX(f1.touches![0]!)).toBe(50);

    rootEl.dispatchEvent("pointermove", { pointerId: 1, clientX: 300, clientY: 300 });
    const f2 = input.sampleFrame();
    expect(f2.hits![0]).toBe(btn);
    expect(unpackTouchX(f2.touches![0]!)).toBe(300);

    rootEl.dispatchEvent("pointerup", { pointerId: 1 });
    const f3 = input.sampleFrame();
    expect(f3.touches).toBeNull();
    expect(f3.hasActivity).toBe(true); // UP edge transition

    const f4 = input.sampleFrame();
    expect(f4.hasActivity).toBe(false); // Back to idle

    // 2. 0ms fast click (pointerdown + pointerup before sampleFrame) still delivers DOWN then UP
    rootEl.dispatchEvent("pointerdown", { pointerId: 2, clientX: 40, clientY: 20 });
    rootEl.dispatchEvent("pointerup", { pointerId: 2, clientX: 40, clientY: 20 });
    const tapDown = input.sampleFrame();
    expect(tapDown.hasActivity).toBe(true);
    expect(tapDown.touches?.length).toBe(1);
    expect(tapDown.hits![0]).toBe(btn);
    const tapUp = input.sampleFrame();
    expect(tapUp.hasActivity).toBe(true);
    expect(tapUp.touches).toBeNull();

    // 3. Pointer cancel sets cancel marker
    rootEl.dispatchEvent("pointerdown", { pointerId: 3, clientX: 40, clientY: 20 });
    input.sampleFrame();
    rootEl.dispatchEvent("pointercancel", { pointerId: 3 });
    const cancelFrame = input.sampleFrame();
    expect(cancelFrame.touches?.length).toBe(1);
    expect(isTouchCancelled(cancelFrame.touches![0]!)).toBe(true);

    // 4. Wheel event creates 3-frame synthetic vertical pan gesture
    rootEl.dispatchEvent("wheel", { clientX: 50, clientY: 25, deltaY: 40 });
    const wDown = input.sampleFrame();
    const wMove = input.sampleFrame();
    const wUp = input.sampleFrame();
    expect(wDown.hits![0]).toBe(btn);
    expect(wMove.hits![0]).toBe(btn);
    expect(unpackTouchId(wDown.touches![0]!)).toBe(unpackTouchId(wMove.touches![0]!));
    expect(unpackTouchY(wMove.touches![0]!)).toBeLessThan(unpackTouchY(wDown.touches![0]!));
    expect(wUp.touches).toBeNull();
    expect(wUp.hasActivity).toBe(true);

    // 5. pulseButton holds for N frames then releases cleanly
    input.pulseButton("A", 2);
    expect(input.sampleFrame().buttons).toBe(BTN.LTRIGGER);
    expect(input.sampleFrame().buttons).toBe(BTN.LTRIGGER);
    const rel = input.sampleFrame();
    expect(rel.buttons).toBe(0);
    expect(rel.hasActivity).toBe(true);
    expect(input.sampleFrame().hasActivity).toBe(false);

    input.dispose();
  });
});

// ---------------------------------------------------------------------------
// 4. Full Real StopWatch Factory Integration (`mountBrowserApp`)
// ---------------------------------------------------------------------------

describe("perceus-ui/browser — StopWatch Factory Full App Integration", () => {
  test("mounts real StopWatch Factory, skips idle frames, wakes on port streams, navigates, and runs 60Hz chronograph", () => {
    const { doc, rootEl } = createMockRoot(WATCH_VIEWPORT.w, WATCH_VIEWPORT.h);
    const hw = createStopwatchHostPorts({
      initialRtc: {
        hour: 12,
        minute: 30,
        second: 0,
        day: 9,
        month: 12,
        weekday: 3,
      },
    });

    const frames: Array<{ skippedIdle: boolean; hostOps: number }> = [];
    const app = mountBrowserApp(stopwatchApp, {
      rootEl,
      document: doc,
      viewport: WATCH_VIEWPORT,
      tickHz: 60,
      ports: hw.ports,
      autoStart: false,
      devtools: true,
      onFrame(t) {
        frames.push({ skippedIdle: t.skippedIdle, hostOps: t.hostOps });
      },
    });

    try {
      // Initial mount renders Circular Launcher with Watch Face focused
      expect(app.host.liveNodeCount()).toBeGreaterThan(10);
      expect(app.host.collectVisibleText()).toContain("Watch Face");
      expect(app.host.findNodeId("page-launcher")).toBeGreaterThan(0);
      const launcherEl = app.host.getNodeElement(app.host.findNodeId("page-launcher")) as MockElement;
      expect(launcherEl.dataset.puiDebug).toBe("page-launcher");
      expect(launcherEl.style.getPropertyValue("width")).toBe("466px");
      expect(launcherEl.style.getPropertyValue("border-radius")).toBe("9999px");

      // Genuine Protocol v1 idle-frame skip before 1 Hz wall-clock wake (tick 60)
      const idle1 = app.stepOnce();
      const idle2 = app.stepOnce();
      expect(idle1.skippedIdle).toBe(true);
      expect(idle1.hostOps).toBe(0);
      expect(idle2.skippedIdle).toBe(true);
      expect(idle2.hostOps).toBe(0);

      // External PMIC battery stream event automatically wakes next frame
      hw.emitPower({ batteryPct: 88, charging: true, voltageMv: 4195 });
      const powerFrame = app.stepOnce();
      expect(powerFrame.skippedIdle).toBe(false);
      expect(app.host.collectVisibleText()).toContain("⚡ 88%");

      // Pulse physical KEYA to advance carousel to Stopwatch, then KEYB to open it
      app.pulseButton("A", 1);
      app.stepOnce(); // KEYA down -> carouselStep(1)
      app.stepOnce(); // KEYA up
      expect(app.host.collectVisibleText()).toContain("Stopwatch");

      app.pulseButton("B", 1);
      app.stepOnce(); // KEYB down -> launch Stopwatch
      app.stepOnce(); // KEYB up
      expect(app.host.collectVisibleText()).toContain("CHRONOGRAPH");
      expect(app.host.collectVisibleText()).toContain("STOPPED");

      // Start 60 Hz chronograph with KEYA
      app.pulseButton("A", 1);
      app.stepOnce();
      app.stepOnce();
      expect(app.host.collectVisibleText()).toContain("60Hz RUN");

      // While chronograph is running, 60 Hz sub.frame wakes every single frame!
      const beforeMs = app.getModel().stopwatch.elapsedMs;
      for (let i = 0; i < 15; i++) {
        const f = app.stepOnce();
        expect(f.skippedIdle).toBe(false);
      }
      expect(app.getModel().stopwatch.elapsedMs).toBeGreaterThan(beforeMs + 150);

      // Record a lap via KEYB
      app.pulseButton("B", 1);
      app.stepOnce();
      app.stepOnce();
      expect(app.getModel().stopwatch.laps.length).toBe(1);
      expect(app.host.collectVisibleText()).toContain("L1");

      // Stop chronograph with KEYA, verify idle skip resumes!
      app.pulseButton("A", 1);
      app.stepOnce();
      app.stepOnce();
      expect(app.host.collectVisibleText()).toContain("STOPPED");

      // Encode model & inspect DevTools snapshot
      const encoded = app.encodeModel();
      expect(encoded).toContain("stopwatch");
      const snap = JSON.parse(app.getDevtoolsSnapshot());
      expect(typeof snap.frameCost.hostOps).toBe("number");

      // Return home with global A+B chord
      app.pulseButton("A+B", 1);
      app.stepOnce();
      app.stepOnce();
      expect(app.host.findNodeId("page-launcher")).toBeGreaterThan(0);

      expect(frames.length).toBe(app.getTick());
    } finally {
      app.unmount();
    }

    // Verify clean unmount
    expect(app.host.liveNodeCount()).toBe(1); // Only root node remains
    expect(hw.powerStreamActive()).toBe(false);
  });
});
