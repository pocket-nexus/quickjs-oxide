/**
 * Dual-Mode M5Stack StopWatch Factory Browser Simulator Entry (`main.ts`).
 *
 * Route 1: Pure Browser JS — mounts real `examples/perceus-ui/stopwatch-factory/app.tsx`
 *          via `perceus-ui/browser` (`mountBrowserApp`).
 * Route 2: WASM Simulator — loads AOT `.oxc` bytecode + `styles.json` from `qjsc ui build`
 *          inside `quickjs-oxide-web` (`UiSession`), driving the exact same DOM renderer
 *          and hardware peripheral controller.
 */

import {
  BrowserInputController,
  createBrowserDomHost,
  mountBrowserApp,
  type BrowserAppHandle,
  type BrowserDomHost,
} from "perceus-ui/browser";
import stopwatchApp from "../../../examples/perceus-ui/stopwatch-factory/app.tsx";
import { installBrowserM5Bridge } from "./m5_bridge";
import {
  BUTTON_MASKS,
  BrowserWatchHardware,
  PORT_SCHEMAS,
  type PortLogEntry,
  type SimRuntimeMode,
  type WasmPortBridge,
} from "./hardware_ports";

// ---------------------------------------------------------------------------
// Cross-Track WASM Package Contract (`./pkg/quickjs_oxide_web.js`)
// ---------------------------------------------------------------------------

interface WasmTickResult {
  readonly tick: number;
  readonly skippedIdle: boolean;
  readonly flags: number;
  readonly didStep: boolean;
  readonly didView: boolean;
  readonly didCheckpoint: boolean;
  readonly nextWake: number;
  readonly sceneChecksum: string;
  readonly hostOps: number;
  readonly instructions: number;
  readonly allocBytes: number;
  readonly gcCollections: number;
  readonly liveNodes: number;
  readonly devtoolsSnapshot?: string;
}

interface WasmUiSession {
  registerPortSchema(
    portName: string,
    commandsJson: string,
    requestsJson: string,
    streamsJson: string,
  ): void;
  loadOxc(oxcBytes: Uint8Array): void;
  mount(): void;
  mountWithEncodedModel(encoded: string): void;
  tick(
    tick: number,
    buttons: number,
    touches: Uint32Array,
    hits: Int32Array,
  ): WasmTickResult;
  emitStreamEvent(port: string, op: string, payloadJson: string): void;
  deliverRequestJson(reqId: number, ok: boolean, payloadJson: string): void;
  encodeModel(): string;
  devtoolsSnapshot(): string;
  sceneChecksum(): string;
  liveNodeCount(): number;
  schema(): string;
  teardown(): void;
}

interface WasmPkgModule {
  default: (wasmUrl: string) => Promise<unknown>;
  UiSession: new (
    wasmCallbacks: BrowserDomHost["wasmCallbacks"],
    onPortCall: (
      kind: "command" | "request" | "stream_start" | "stream_stop",
      port: string,
      op: string,
      reqId: number,
      argsJson: string,
    ) => void,
    width: number,
    height: number,
    tickHz: number,
  ) => WasmUiSession;
}

interface ParsedDevtoolsSnapshot {
  readonly frameCost?: {
    readonly messages: number;
    readonly bindingsEvaluated: number;
    readonly hostOps: number;
    readonly nodesCreated: number;
    readonly nodesDestroyed: number;
    readonly droppedRowMessages: number;
  };
  readonly messages?: ReadonlyArray<{
    readonly seq: number;
    readonly tick: number;
    readonly tx: string;
    readonly path: string;
    readonly args: unknown[];
    readonly dirtyBits: string;
  }>;
}

interface ActiveFrameRow {
  readonly tick: number;
  readonly hostOps: number;
  readonly messages: number;
  readonly bindings: number;
  readonly instructions: number | null;
  readonly gcCollections: number | null;
}

interface TxMsgRow {
  readonly seq: number;
  readonly tick: number;
  readonly tx: string;
  readonly path: string;
  readonly argsSummary: string;
  readonly dirtyBits: string;
}

interface CachedWasmArtifacts {
  readonly wasmMod: WasmPkgModule;
  readonly oxcBytes: Uint8Array;
  readonly stylesJson: string;
  readonly styleCount: number;
  readonly manifestText: string;
}

// ---------------------------------------------------------------------------
// DOM Lookups
// ---------------------------------------------------------------------------

function byId<T extends HTMLElement>(id: string): T {
  const el = document.getElementById(id);
  if (!el) throw new Error(`Missing required DOM element #${id}`);
  return el as T;
}

const dom = {
  modeJsBtn: byId<HTMLButtonElement>("mode-js-btn"),
  modeWasmBtn: byId<HTMLButtonElement>("mode-wasm-btn"),
  preserveModelToggle: byId<HTMLInputElement>("preserve-model-toggle"),
  coldResetBtn: byId<HTMLButtonElement>("btn-cold-reset"),
  pauseResumeBtn: byId<HTMLButtonElement>("btn-pause-resume"),
  stepOnceBtn: byId<HTMLButtonElement>("btn-step-once"),

  statusEngineBadge: byId<HTMLElement>("status-engine-badge"),
  statusSchema: byId<HTMLElement>("status-schema"),
  statusChecksum: byId<HTMLElement>("status-checksum"),

  imuStreamBadge: byId<HTMLElement>("imu-stream-badge"),
  imuSampleCount: byId<HTMLElement>("imu-sample-count"),
  imuAutoWave: byId<HTMLInputElement>("imu-auto-wave"),
  imuTiltX: byId<HTMLInputElement>("imu-tilt-x"),
  imuTiltXVal: byId<HTMLElement>("imu-tilt-x-val"),
  imuTiltY: byId<HTMLInputElement>("imu-tilt-y"),
  imuTiltYVal: byId<HTMLElement>("imu-tilt-y-val"),

  powerStreamBadge: byId<HTMLElement>("power-stream-badge"),
  pmicBattery: byId<HTMLInputElement>("pmic-battery"),
  pmicBatteryVal: byId<HTMLElement>("pmic-battery-val"),
  pmicCharging: byId<HTMLInputElement>("pmic-charging"),
  pmicBrightnessBar: byId<HTMLElement>("pmic-brightness-bar"),
  pmicBrightnessVal: byId<HTMLElement>("pmic-brightness-val"),
  pmicVolumeBar: byId<HTMLElement>("pmic-volume-bar"),
  pmicVolumeVal: byId<HTMLElement>("pmic-volume-val"),

  hwAudioToggle: byId<HTMLInputElement>("hw-audio-toggle"),
  hwBuzzerLed: byId<HTMLElement>("hw-buzzer-led"),
  hwBuzzerStatus: byId<HTMLElement>("hw-buzzer-status"),
  hwVibeLed: byId<HTMLElement>("hw-vibe-led"),
  hwVibeStatus: byId<HTMLElement>("hw-vibe-status"),

  watchBezel: byId<HTMLElement>("watch-bezel"),
  screen: byId<HTMLElement>("screen"),
  screenOverlay: byId<HTMLElement>("screen-overlay"),
  screenOverlayMsg: byId<HTMLElement>("screen-overlay-msg"),

  kpiClockState: byId<HTMLElement>("kpi-clock-state"),
  kpiTick: byId<HTMLElement>("kpi-tick"),
  kpiWakeBadge: byId<HTMLElement>("kpi-wake-badge"),
  kpiWakeDetail: byId<HTMLElement>("kpi-wake-detail"),
  kpiHostOps: byId<HTMLElement>("kpi-host-ops"),
  kpiLastActiveOps: byId<HTMLElement>("kpi-last-active-ops"),
  kpiLiveNodes: byId<HTMLElement>("kpi-live-nodes"),

  wasmKpiSection: byId<HTMLElement>("wasm-kpi-section"),
  kpiGcBadge: byId<HTMLElement>("kpi-gc-badge"),
  kpiInsns: byId<HTMLElement>("kpi-insns"),
  kpiAllocBytes: byId<HTMLElement>("kpi-alloc-bytes"),
  kpiGcCount: byId<HTMLElement>("kpi-gc-count"),

  copyModelBtn: byId<HTMLButtonElement>("btn-copy-model"),
  modelJsonView: byId<HTMLPreElement>("model-json-view"),
  frameCostList: byId<HTMLTableSectionElement>("frame-cost-list"),
  txMsgList: byId<HTMLElement>("tx-msg-list"),
  clearPortsBtn: byId<HTMLButtonElement>("btn-clear-ports"),
  portsLogList: byId<HTMLElement>("ports-log-list"),

  artifactRoute: byId<HTMLElement>("artifact-route"),
  artifactOxcSize: byId<HTMLElement>("artifact-oxc-size"),
  artifactStylesCount: byId<HTMLElement>("artifact-styles-count"),
  artifactSchemaHash: byId<HTMLElement>("artifact-schema-hash"),
  artifactChecksum: byId<HTMLElement>("artifact-checksum"),
  artifactManifestView: byId<HTMLPreElement>("artifact-manifest-view"),
};

// ---------------------------------------------------------------------------
// Simulator Controller State
// ---------------------------------------------------------------------------

const VIEWPORT = { w: 466, h: 466 } as const;
const TICK_HZ = 60;
const STEP_MS = 1000 / TICK_HZ;
const MAX_FRAME_ROWS = 40;
const MAX_TX_ROWS = 40;
const EMPTY_TOUCHES = new Uint32Array(0);
const EMPTY_HITS = new Int32Array(0);

let activeMode: SimRuntimeMode = "js";
let isPaused = false;
let isSwitching = false;
let activeTab = "model";

// Route 1 (Pure JS)
let jsHandle: BrowserAppHandle<unknown> | null = null;
let preloadedStylesJson: string | undefined = undefined;
let preloadedTextures: Record<string, number> = {};
let jsImuRafId: number | null = null;
let jsImuLastMs = 0;
let jsImuAccumMs = 0;

// Route 2 (WASM `.oxc`)
let wasmArtifactsCache: CachedWasmArtifacts | null = null;
let wasmDomHost: BrowserDomHost | null = null;
let wasmInput: BrowserInputController | null = null;
let wasmSession: WasmUiSession | null = null;
let wasmRafId: number | null = null;
let wasmLastMs = 0;
let wasmAccumMs = 0;
let wasmTick = 0;
let wasmInCall = false;
const pendingWasmOps: Array<() => void> = [];

// Telemetry & DevTools buffers
const frameHistory: ActiveFrameRow[] = [];
const txHistory: TxMsgRow[] = [];
let lastActiveHostOps = 0;
let lastModelRefreshMs = 0;
let lastEncodedModelStr = "";
let lastSchemaStr = "v1";
let lastChecksumStr = "0x00000000";
let buzzerTimer: number | null = null;
let vibeTimer: number | null = null;

// Held physical buttons (pointer + keyboard merged by key name)
type HwButtonKey = keyof typeof BUTTON_MASKS;
const heldButtonsBySource = new Map<HwButtonKey, Set<string>>();

// ---------------------------------------------------------------------------
// Hardware Peripheral Controller
// ---------------------------------------------------------------------------

const hardware = new BrowserWatchHardware({
  onStateChange: () => renderHardwarePanel(),
  onBuzzerFlash: (summary, durationMs) => {
    dom.hwBuzzerStatus.textContent = summary;
    dom.hwBuzzerLed.classList.add("is-lit-cyan");
    if (buzzerTimer !== null) window.clearTimeout(buzzerTimer);
    buzzerTimer = window.setTimeout(() => {
      dom.hwBuzzerLed.classList.remove("is-lit-cyan");
      buzzerTimer = null;
    }, durationMs);
  },
  onVibeFlash: (summary, durationMs) => {
    dom.hwVibeStatus.textContent = summary;
    dom.hwVibeLed.classList.add("is-lit-amber");
    dom.watchBezel.classList.remove("vibe-shake");
    // Force reflow so rapid pulses retrigger the subtle haptic animation
    void dom.watchBezel.offsetWidth;
    dom.watchBezel.classList.add("vibe-shake");
    if (vibeTimer !== null) window.clearTimeout(vibeTimer);
    vibeTimer = window.setTimeout(() => {
      dom.hwVibeLed.classList.remove("is-lit-amber");
      dom.watchBezel.classList.remove("vibe-shake");
      vibeTimer = null;
    }, durationMs);
  },
  onPortLog: () => {
    if (activeTab === "ports") {
      renderPortsLog();
    }
  },
});

// ---------------------------------------------------------------------------
// Safe Re-entrancy Guard for WASM `UiSession` Calls
// ---------------------------------------------------------------------------

function enqueueOrRunWasm(fn: () => void): void {
  if (wasmInCall) {
    pendingWasmOps.push(fn);
  } else {
    fn();
  }
}

function flushPendingWasmOps(): void {
  while (pendingWasmOps.length > 0 && wasmSession && !wasmInCall) {
    const op = pendingWasmOps.shift()!;
    op();
  }
}

function createWasmPortBridge(session: WasmUiSession): WasmPortBridge {
  return {
    emitStreamEvent(port: string, op: string, payloadJson: string) {
      enqueueOrRunWasm(() => {
        if (wasmSession === session) {
          wasmInCall = true;
          try {
            session.emitStreamEvent(port, op, payloadJson);
          } finally {
            wasmInCall = false;
          }
        }
      });
    },
    deliverRequestJson(reqId: number, ok: boolean, payloadJson: string) {
      enqueueOrRunWasm(() => {
        if (wasmSession === session) {
          wasmInCall = true;
          try {
            session.deliverRequestJson(reqId, ok, payloadJson);
          } finally {
            wasmInCall = false;
          }
        }
      });
    },
  };
}

// ---------------------------------------------------------------------------
// Artifact & WASM Loading
// ---------------------------------------------------------------------------

function countCompiledStyles(stylesJson: string): number {
  try {
    const parsed: unknown = JSON.parse(stylesJson);
    if (Array.isArray(parsed)) return parsed.length;
    if (parsed && typeof parsed === "object") {
      const obj = parsed as Record<string, unknown>;
      if (Array.isArray(obj.styles)) return obj.styles.length;
      if (obj.classes && typeof obj.classes === "object") {
        return Object.keys(obj.classes as Record<string, unknown>).length;
      }
      return Object.keys(obj).length;
    }
  } catch {
    // ignore malformed json
  }
  return 0;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  return `${(bytes / 1024).toFixed(1)} KB (${bytes.toLocaleString()} B)`;
}

async function prefetchArtifactSummary(): Promise<void> {
  try {
    const [manifestRes, stylesRes, oxcHead] = await Promise.all([
      fetch("./artifacts/manifest.json"),
      fetch("./artifacts/styles.json"),
      fetch("./artifacts/app.oxc", { method: "HEAD" }),
    ]);

    if (manifestRes.ok) {
      const text = await manifestRes.text();
      try {
        dom.artifactManifestView.textContent = JSON.stringify(JSON.parse(text), null, 2);
      } catch {
        dom.artifactManifestView.textContent = text;
      }
    } else {
      dom.artifactManifestView.textContent =
        "manifest.json not found yet — build artifacts with serve-stopwatch-sim.mjs.";
    }

    if (stylesRes.ok) {
      const stylesText = await stylesRes.text();
      dom.artifactStylesCount.textContent = `${countCompiledStyles(stylesText)} compiled rules`;
    }

    if (oxcHead.ok) {
      const len = Number(oxcHead.headers.get("content-length") ?? 0);
      if (len > 0) {
        dom.artifactOxcSize.textContent = formatBytes(len);
      }
    }
  } catch {
    dom.artifactManifestView.textContent = "Artifacts unavailable (offline or not built yet).";
  }
}

async function loadWasmArtifacts(): Promise<CachedWasmArtifacts> {
  if (wasmArtifactsCache) return wasmArtifactsCache;

  const wasmJsUrl = new URL("./pkg/quickjs_oxide_web.js", window.location.href).href;
  const wasmBinUrl = new URL("./pkg/quickjs_oxide_web_bg.wasm", window.location.href).href;

  const [wasmMod, oxcRes, stylesRes, manifestRes] = await Promise.all([
    import(/* @vite-ignore */ wasmJsUrl) as Promise<WasmPkgModule>,
    fetch("./artifacts/app.oxc"),
    fetch("./artifacts/styles.json"),
    fetch("./artifacts/manifest.json"),
  ]);

  if (!oxcRes.ok) {
    throw new Error(`Failed to fetch ./artifacts/app.oxc (HTTP ${oxcRes.status})`);
  }
  if (!stylesRes.ok) {
    throw new Error(`Failed to fetch ./artifacts/styles.json (HTTP ${stylesRes.status})`);
  }

  await wasmMod.default(wasmBinUrl);

  const oxcBytes = new Uint8Array(await oxcRes.arrayBuffer());
  const stylesJson = await stylesRes.text();
  const styleCount = countCompiledStyles(stylesJson);
  const manifestText = manifestRes.ok ? await manifestRes.text() : "{}";

  wasmArtifactsCache = {
    wasmMod,
    oxcBytes,
    stylesJson,
    styleCount,
    manifestText,
  };

  dom.artifactOxcSize.textContent = formatBytes(oxcBytes.byteLength);
  dom.artifactStylesCount.textContent = `${styleCount} compiled rules`;
  try {
    dom.artifactManifestView.textContent = JSON.stringify(JSON.parse(manifestText), null, 2);
  } catch {
    dom.artifactManifestView.textContent = manifestText;
  }

  return wasmArtifactsCache;
}

// ---------------------------------------------------------------------------
// Runtime Mounting & Teardown (Route 1 JS & Route 2 WASM)
// ---------------------------------------------------------------------------

function showScreenOverlay(html: string | null): void {
  if (html === null) {
    dom.screenOverlay.classList.add("is-hidden");
    dom.screenOverlayMsg.innerHTML = "";
  } else {
    dom.screenOverlayMsg.innerHTML = html;
    dom.screenOverlay.classList.remove("is-hidden");
  }
}

function captureCurrentEncodedModel(): string | undefined {
  try {
    if (activeMode === "js" && jsHandle) {
      return jsHandle.encodeModel();
    }
    if (activeMode === "wasm" && wasmSession) {
      return wasmSession.encodeModel();
    }
  } catch (err) {
    console.warn("Failed to encode model before switching mode:", err);
  }
  return undefined;
}

function teardownActiveRuntime(): void {
  // Tear down Route 1 (JS)
  if (jsImuRafId !== null) {
    cancelAnimationFrame(jsImuRafId);
    jsImuRafId = null;
  }
  if (jsHandle) {
    try {
      jsHandle.unmount();
    } catch (err) {
      console.warn("Error unmounting JS handle:", err);
    }
    jsHandle = null;
  }

  // Tear down Route 2 (WASM)
  if (wasmRafId !== null) {
    cancelAnimationFrame(wasmRafId);
    wasmRafId = null;
  }
  pendingWasmOps.length = 0;
  if (wasmInput) {
    wasmInput.dispose();
    wasmInput = null;
  }
  if (wasmSession) {
    try {
      wasmSession.teardown();
    } catch (err) {
      console.warn("Error tearing down WASM session:", err);
    }
    wasmSession = null;
  }
  if (wasmDomHost) {
    wasmDomHost.reset();
    wasmDomHost = null;
  }

  hardware.setExternalEventNotifier(null);
  dom.screen.replaceChildren();
}

function mountJsRuntime(initialEncodedModel?: string): void {
  activeMode = "js";
  hardware.setMode("js", null);
  showScreenOverlay(null);
  updateModeChrome();

  const handle = mountBrowserApp(stopwatchApp, {
    rootEl: dom.screen,
    viewport: VIEWPORT,
    tickHz: TICK_HZ,
    ports: hardware.jsPorts,
    stylesJson: preloadedStylesJson,
    textures: preloadedTextures,
    initialEncodedModel,
    devtools: true,
    onFrame: (stats) => {
      const h = jsHandle;
      const checksum = h ? h.host.checksumHex() : lastChecksumStr;
      const devtoolsSnapshot =
        !stats.skippedIdle && h ? h.getDevtoolsSnapshot() : undefined;
      handleFrameTelemetry({
        tick: stats.tick,
        skippedIdle: stats.skippedIdle,
        wake: stats.nextWake,
        hostOps: stats.hostOps,
        liveNodes: stats.liveNodes,
        checksum,
        devtoolsSnapshot,
        frameCostMessages: stats.frameCost.messages,
        frameCostBindings: stats.frameCost.bindingsEvaluated,
        wasmMetrics: null,
      });
    },
  });

  jsHandle = handle;
  lastSchemaStr = stopwatchApp.schemaHash ?? "v1";
  lastChecksumStr = handle.host.checksumHex();
  dom.statusSchema.textContent = lastSchemaStr;
  dom.artifactSchemaHash.textContent = lastSchemaStr;
  dom.statusChecksum.textContent = lastChecksumStr;
  dom.artifactChecksum.textContent = lastChecksumStr;
  dom.kpiLiveNodes.textContent = String(handle.host.liveNodeCount());

  hardware.setExternalEventNotifier(() => {
    jsHandle?.notifyExternalEvent();
  });

  if (isPaused) {
    handle.pause();
  }

  // Re-apply any currently held hardware buttons
  applyHeldButtonsToActiveRuntime();

  // Start lightweight 60 Hz IMU pump loop for JS mode (no-ops unless Sensors page is active)
  jsImuLastMs = performance.now();
  jsImuAccumMs = 0;
  const pumpJsImu = (nowMs: number) => {
    if (activeMode !== "js" || jsHandle !== handle) return;
    const dt = Math.min(100, Math.max(0, nowMs - jsImuLastMs));
    jsImuLastMs = nowMs;
    if (!isPaused && hardware.imuStreamActive()) {
      jsImuAccumMs += dt;
      if (jsImuAccumMs >= STEP_MS) {
        jsImuAccumMs %= STEP_MS;
        hardware.pumpImuFrame(nowMs * 0.001);
        dom.imuSampleCount.textContent = `${hardware.imuSamplesEmitted} samples`;
      }
    }
    jsImuRafId = requestAnimationFrame(pumpJsImu);
  };
  jsImuRafId = requestAnimationFrame(pumpJsImu);

  refreshModelView(true);
  renderHardwarePanel();
}

async function mountWasmRuntime(initialEncodedModel?: string): Promise<void> {
  activeMode = "wasm";
  updateModeChrome();
  showScreenOverlay(
    `<strong>Loading quickjs-oxide WASM &amp; app.oxc…</strong><br/>Fetching compiled bytecode and styles.`,
  );

  let artifacts: CachedWasmArtifacts;
  try {
    artifacts = await loadWasmArtifacts();
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    showScreenOverlay(
      `<strong>WASM Simulator artifacts unavailable</strong><br/>` +
        `<span style="color:#94a3b8">${escapeHtml(msg)}</span><br/><br/>` +
        `Run <code>node scripts/web/serve-stopwatch-sim.mjs</code> (without <code>--skip-wasm</code>) ` +
        `or switch back to <strong>Route 1: Pure Browser JS</strong>.`,
    );
    throw err;
  }

  const domHost = createBrowserDomHost({
    rootEl: dom.screen,
    viewport: VIEWPORT,
    tickHz: TICK_HZ,
    stylesJson: artifacts.stylesJson,
  });

  const input = new BrowserInputController(dom.screen, domHost);

  const session = new artifacts.wasmMod.UiSession(
    domHost.wasmCallbacks,
    (kind, port, op, reqId, argsJson) => {
      hardware.handleWasmPortCall(kind, port, op, reqId, argsJson);
    },
    VIEWPORT.w,
    VIEWPORT.h,
    TICK_HZ,
  );

  wasmDomHost = domHost;
  wasmInput = input;
  wasmSession = session;
  wasmTick = 0;

  const bridge = createWasmPortBridge(session);
  hardware.setMode("wasm", bridge);

  wasmInCall = true;
  try {
    for (const schema of PORT_SCHEMAS) {
      session.registerPortSchema(
        schema.name,
        JSON.stringify(schema.commands),
        JSON.stringify(schema.requests),
        JSON.stringify(schema.streams),
      );
    }
    session.loadOxc(artifacts.oxcBytes);
    if (initialEncodedModel) {
      session.mountWithEncodedModel(initialEncodedModel);
    } else {
      session.mount();
    }
  } finally {
    wasmInCall = false;
  }

  flushPendingWasmOps();
  hardware.flushPendingWasmStreams();

  lastSchemaStr = session.schema() || "v1";
  lastChecksumStr = session.sceneChecksum() || domHost.checksumHex();
  dom.statusSchema.textContent = lastSchemaStr;
  dom.artifactSchemaHash.textContent = lastSchemaStr;
  dom.statusChecksum.textContent = lastChecksumStr;
  dom.artifactChecksum.textContent = lastChecksumStr;
  dom.kpiLiveNodes.textContent = String(session.liveNodeCount());

  showScreenOverlay(null);
  applyHeldButtonsToActiveRuntime();

  // Execute initial tick 0 immediately so the first frame paints right away
  stepWasmTick(performance.now());

  wasmLastMs = performance.now();
  wasmAccumMs = 0;
  const loopWasm = (nowMs: number) => {
    if (activeMode !== "wasm" || wasmSession !== session) return;
    const dt = Math.min(100, Math.max(0, nowMs - wasmLastMs));
    wasmLastMs = nowMs;
    if (!isPaused) {
      wasmAccumMs += dt;
      let steps = 0;
      while (wasmAccumMs >= STEP_MS && steps < 2) {
        wasmAccumMs -= STEP_MS;
        stepWasmTick(nowMs);
        steps += 1;
      }
      if (wasmAccumMs > STEP_MS * 2) {
        wasmAccumMs = 0;
      }
    }
    wasmRafId = requestAnimationFrame(loopWasm);
  };
  wasmRafId = requestAnimationFrame(loopWasm);

  refreshModelView(true);
  renderHardwarePanel();
}

function stepWasmTick(nowMs: number): void {
  if (!wasmSession || !wasmInput || !wasmDomHost) return;

  // Flush deferred port responses & power status before ticking the VM
  flushPendingWasmOps();
  hardware.flushPendingWasmStreams();

  if (hardware.imuStreamActive()) {
    hardware.pumpImuFrame(nowMs * 0.001);
    dom.imuSampleCount.textContent = `${hardware.imuSamplesEmitted} samples`;
  }

  const sample = wasmInput.sampleFrame();
  let res: WasmTickResult;
  wasmInCall = true;
  try {
    res = wasmSession.tick(
      wasmTick,
      sample.buttons,
      sample.touches ?? EMPTY_TOUCHES,
      sample.hits ?? EMPTY_HITS,
    );
  } finally {
    wasmInCall = false;
  }
  wasmTick += 1;

  flushPendingWasmOps();

  const hostOps = typeof res.hostOps === "number" ? res.hostOps : wasmDomHost.consumeFrameHostOps();
  const liveNodes =
    typeof res.liveNodes === "number" ? res.liveNodes : wasmSession.liveNodeCount();
  const checksum = res.sceneChecksum || wasmDomHost.checksumHex();

  handleFrameTelemetry({
    tick: res.tick,
    skippedIdle: res.skippedIdle,
    wake: res.nextWake,
    hostOps,
    liveNodes,
    checksum,
    devtoolsSnapshot: res.devtoolsSnapshot,
    wasmMetrics: {
      instructions: res.instructions,
      allocBytes: res.allocBytes,
      gcCollections: res.gcCollections,
    },
  });
}

async function switchMode(nextMode: SimRuntimeMode, coldReset = false): Promise<void> {
  if (isSwitching) return;
  if (!coldReset && nextMode === activeMode && (jsHandle || wasmSession)) return;

  isSwitching = true;
  try {
    const shouldPreserve = !coldReset && dom.preserveModelToggle.checked;
    const encodedModel = shouldPreserve ? captureCurrentEncodedModel() : undefined;

    teardownActiveRuntime();

    if (coldReset) {
      frameHistory.length = 0;
      txHistory.length = 0;
      lastActiveHostOps = 0;
      renderFrameCostTable();
      renderTxLog();
    }

    if (nextMode === "js") {
      mountJsRuntime(encodedModel);
    } else {
      await mountWasmRuntime(encodedModel);
    }
  } catch (err) {
    console.error("Failed to switch simulator mode:", err);
  } finally {
    isSwitching = false;
  }
}

// ---------------------------------------------------------------------------
// Telemetry & DevTools Rendering
// ---------------------------------------------------------------------------

function handleFrameTelemetry(frame: {
  readonly tick: number;
  readonly skippedIdle: boolean;
  readonly wake: number;
  readonly hostOps: number;
  readonly liveNodes: number;
  readonly checksum: string;
  readonly devtoolsSnapshot?: string;
  readonly frameCostMessages?: number;
  readonly frameCostBindings?: number;
  readonly wasmMetrics: {
    readonly instructions: number;
    readonly allocBytes: number;
    readonly gcCollections: number;
  } | null;
}): void {
  dom.kpiTick.textContent = String(frame.tick);
  dom.kpiHostOps.textContent = String(frame.hostOps);
  dom.kpiLiveNodes.textContent = String(frame.liveNodes);

  if (frame.skippedIdle) {
    dom.kpiWakeBadge.textContent = "IDLE SKIPPED (0 ops)";
    dom.kpiWakeBadge.className = "wake-pill wake-idle";
  } else {
    dom.kpiWakeBadge.textContent = "ACTIVE";
    dom.kpiWakeBadge.className = "wake-pill wake-active";
    lastActiveHostOps = frame.hostOps;
    dom.kpiLastActiveOps.textContent = `last active: ${lastActiveHostOps}`;
  }

  dom.kpiWakeDetail.textContent =
    frame.wake === -1 || frame.wake > 1_000_000 ? "wake ∞" : `wake ${frame.wake}`;

  if (frame.checksum && frame.checksum !== lastChecksumStr) {
    lastChecksumStr = frame.checksum;
    dom.statusChecksum.textContent = lastChecksumStr;
    dom.artifactChecksum.textContent = lastChecksumStr;
  }

  if (frame.wasmMetrics) {
    dom.wasmKpiSection.classList.remove("is-inactive");
    dom.kpiInsns.textContent = frame.wasmMetrics.instructions.toLocaleString();
    dom.kpiAllocBytes.textContent = `${frame.wasmMetrics.allocBytes.toLocaleString()} B`;
    dom.kpiGcCount.textContent = String(frame.wasmMetrics.gcCollections);
    if (frame.wasmMetrics.gcCollections === 0) {
      dom.kpiGcBadge.textContent = "0 GC · Zero-Alloc";
      dom.kpiGcBadge.className = "gc-badge is-zero-gc";
    } else {
      dom.kpiGcBadge.textContent = `${frame.wasmMetrics.gcCollections} GC`;
      dom.kpiGcBadge.className = "gc-badge is-gc-active";
    }
  } else {
    dom.wasmKpiSection.classList.add("is-inactive");
    dom.kpiInsns.textContent = "—";
    dom.kpiAllocBytes.textContent = "—";
    dom.kpiGcCount.textContent = "—";
    dom.kpiGcBadge.textContent = "N/A (JS Mode)";
    dom.kpiGcBadge.className = "gc-badge";
  }

  // Record active frames & transaction trace
  if (!frame.skippedIdle) {
    let parsed: ParsedDevtoolsSnapshot | null = null;
    if (frame.devtoolsSnapshot) {
      try {
        parsed = JSON.parse(frame.devtoolsSnapshot) as ParsedDevtoolsSnapshot;
      } catch {
        parsed = null;
      }
    }

    const msgCount =
      frame.frameCostMessages ?? parsed?.frameCost?.messages ?? parsed?.messages?.length ?? 0;
    const bindsCount = frame.frameCostBindings ?? parsed?.frameCost?.bindingsEvaluated ?? 0;

    frameHistory.unshift({
      tick: frame.tick,
      hostOps: frame.hostOps,
      messages: msgCount,
      bindings: bindsCount,
      instructions: frame.wasmMetrics ? frame.wasmMetrics.instructions : null,
      gcCollections: frame.wasmMetrics ? frame.wasmMetrics.gcCollections : null,
    });
    if (frameHistory.length > MAX_FRAME_ROWS) {
      frameHistory.length = MAX_FRAME_ROWS;
    }

    if (parsed?.messages && parsed.messages.length > 0) {
      for (const m of parsed.messages) {
        txHistory.unshift({
          seq: m.seq,
          tick: m.tick,
          tx: m.tx,
          path: m.path,
          argsSummary: m.args.length > 0 ? JSON.stringify(m.args) : "()",
          dirtyBits: m.dirtyBits,
        });
      }
      if (txHistory.length > MAX_TX_ROWS) {
        txHistory.length = MAX_TX_ROWS;
      }
    }

    if (activeTab === "frame-cost") {
      renderFrameCostTable();
      renderTxLog();
    }
    refreshModelView(false);
  }
}

function refreshModelView(force: boolean): void {
  const now = performance.now();
  if (!force && (activeTab !== "model" || now - lastModelRefreshMs < 150)) {
    return;
  }
  lastModelRefreshMs = now;

  const encoded = captureCurrentEncodedModel();
  if (!encoded || encoded === lastEncodedModelStr) return;
  lastEncodedModelStr = encoded;

  try {
    dom.modelJsonView.textContent = JSON.stringify(JSON.parse(encoded), null, 2);
  } catch {
    dom.modelJsonView.textContent = encoded;
  }
}

function renderFrameCostTable(): void {
  if (frameHistory.length === 0) {
    dom.frameCostList.innerHTML =
      '<tr><td colspan="6" class="empty-cell">Waiting for active frames…</td></tr>';
    return;
  }
  const rows = frameHistory
    .map(
      (r) =>
        `<tr>` +
        `<td>#${r.tick}</td>` +
        `<td>${r.hostOps}</td>` +
        `<td>${r.messages}</td>` +
        `<td>${r.bindings}</td>` +
        `<td>${r.instructions !== null ? r.instructions.toLocaleString() : "—"}</td>` +
        `<td>${r.gcCollections !== null ? r.gcCollections : "—"}</td>` +
        `</tr>`,
    )
    .join("");
  dom.frameCostList.innerHTML = rows;
}

function renderTxLog(): void {
  if (txHistory.length === 0) {
    dom.txMsgList.innerHTML = '<div class="hint-text" style="padding:8px">No transactions recorded yet.</div>';
    return;
  }
  dom.txMsgList.innerHTML = txHistory
    .map(
      (m) =>
        `<div class="log-item">` +
        `<div class="log-item-head">` +
        `<span class="log-port">${escapeHtml(m.tx)}</span>` +
        `<span class="log-time">tick #${m.tick} · ${escapeHtml(m.dirtyBits)}</span>` +
        `</div>` +
        `<div class="log-body">${escapeHtml(m.path)} ${escapeHtml(m.argsSummary)}</div>` +
        `</div>`,
    )
    .join("");
}

function renderPortsLog(): void {
  const logs = hardware.getPortLogs();
  if (logs.length === 0) {
    dom.portsLogList.innerHTML =
      '<div class="hint-text" style="padding:8px">No hardware port activity yet.</div>';
    return;
  }
  dom.portsLogList.innerHTML = logs.map(renderPortLogRow).join("");
}

function renderPortLogRow(entry: PortLogEntry): string {
  return (
    `<div class="log-item">` +
    `<div class="log-item-head">` +
    `<span><span class="log-tag log-tag-${entry.kind}">${entry.kind.replace("_", " ")}</span> ` +
    `<span class="log-port">${escapeHtml(entry.port)}.${escapeHtml(entry.op)}</span></span>` +
    `<span class="log-time">${entry.timeStr} · ${entry.mode.toUpperCase()}</span>` +
    `</div>` +
    `<div class="log-body">${escapeHtml(entry.summary)}</div>` +
    `</div>`
  );
}

function renderHardwarePanel(): void {
  // IMU stream state
  const imuOn = hardware.imuStreamActive();
  dom.imuStreamBadge.textContent = imuOn ? "ACTIVE" : "IDLE";
  dom.imuStreamBadge.className = `stream-badge ${imuOn ? "is-active" : "is-idle"}`;
  dom.imuSampleCount.textContent = `${hardware.imuSamplesEmitted} samples`;
  dom.imuTiltXVal.textContent = `${hardware.tiltX.toFixed(2)}g`;
  dom.imuTiltYVal.textContent = `${hardware.tiltY.toFixed(2)}g`;

  // PMIC power state
  const powerOn = hardware.powerStreamActive();
  dom.powerStreamBadge.textContent = powerOn ? "ACTIVE" : "IDLE";
  dom.powerStreamBadge.className = `stream-badge ${powerOn ? "is-active" : "is-idle"}`;
  const snap = hardware.getPowerSnapshot();
  dom.pmicBatteryVal.textContent = `${snap.batteryPct}% · ${snap.voltageMv} mV`;

  // Brightness & Volume meters + live AMOLED screen brightness filter
  dom.pmicBrightnessBar.style.width = `${hardware.brightness}%`;
  dom.pmicBrightnessVal.textContent = `${hardware.brightness}%`;
  const screenFilter = (0.28 + (hardware.brightness / 100) * 0.72).toFixed(3);
  dom.screen.style.filter = `brightness(${screenFilter})`;

  dom.pmicVolumeBar.style.width = `${hardware.volume}%`;
  dom.pmicVolumeVal.textContent = `${hardware.volume}%`;

  // Buzzer / Vibe readouts
  dom.hwBuzzerStatus.textContent = hardware.lastBuzzerSummary;
  dom.hwVibeStatus.textContent = hardware.lastVibeSummary;
}

function updateModeChrome(): void {
  const isJs = activeMode === "js";
  dom.modeJsBtn.classList.toggle("is-active", isJs);
  dom.modeWasmBtn.classList.toggle("is-active", !isJs);

  dom.statusEngineBadge.textContent = isJs ? "JS Runtime" : "WASM quickjs-oxide";
  dom.statusEngineBadge.className = `engine-badge ${isJs ? "engine-js" : "engine-wasm"}`;
  dom.artifactRoute.textContent = isJs
    ? "Route 1 · Pure Browser JS (perceus-ui/browser)"
    : "Route 2 · WASM Simulator (quickjs-oxide .oxc)";

  dom.pauseResumeBtn.textContent = isPaused ? "Resume" : "Pause";
  dom.stepOnceBtn.disabled = !isPaused;
  dom.kpiClockState.textContent = isPaused ? "PAUSED" : "60 Hz LIVE";
  dom.kpiClockState.className = `panel-badge ${isPaused ? "badge-paused" : "badge-live"}`;
}

function escapeHtml(str: string): string {
  return str
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

// ---------------------------------------------------------------------------
// Hardware Button Wiring (Pointer + Keyboard)
// ---------------------------------------------------------------------------

function setButtonSource(btnKey: HwButtonKey, source: string, pressed: boolean): void {
  let sources = heldButtonsBySource.get(btnKey);
  if (!sources) {
    sources = new Set<string>();
    heldButtonsBySource.set(btnKey, sources);
  }
  const wasPressed = sources.size > 0;
  if (pressed) {
    sources.add(source);
  } else {
    sources.delete(source);
  }
  const isNowPressed = sources.size > 0;

  if (wasPressed !== isNowPressed) {
    const mask = BUTTON_MASKS[btnKey];
    if (activeMode === "js") {
      jsHandle?.setButton(mask, isNowPressed);
    } else {
      wasmInput?.setButton(mask, isNowPressed);
    }
    document
      .querySelectorAll<HTMLElement>(`[data-hw-btn="${btnKey}"]`)
      .forEach((el) => el.classList.toggle("is-pressed", isNowPressed));
  }
}

function applyHeldButtonsToActiveRuntime(): void {
  for (const [btnKey, sources] of heldButtonsBySource.entries()) {
    if (sources.size > 0) {
      const mask = BUTTON_MASKS[btnKey];
      if (activeMode === "js") {
        jsHandle?.setButton(mask, true);
      } else {
        wasmInput?.setButton(mask, true);
      }
    }
  }
}

function releaseAllButtons(): void {
  for (const btnKey of Object.keys(BUTTON_MASKS) as HwButtonKey[]) {
    const sources = heldButtonsBySource.get(btnKey);
    if (!sources || sources.size === 0) continue;
    sources.clear();
    const mask = BUTTON_MASKS[btnKey];
    if (activeMode === "js") {
      jsHandle?.setButton(mask, false);
    } else {
      wasmInput?.setButton(mask, false);
    }
    document
      .querySelectorAll<HTMLElement>(`[data-hw-btn="${btnKey}"]`)
      .forEach((el) => el.classList.remove("is-pressed"));
  }
}

function wireControls(): void {
  // Mode Switcher
  dom.modeJsBtn.addEventListener("click", () => void switchMode("js"));
  dom.modeWasmBtn.addEventListener("click", () => void switchMode("wasm"));

  // Lifecycle Controls
  dom.coldResetBtn.addEventListener("click", () => void switchMode(activeMode, true));

  dom.pauseResumeBtn.addEventListener("click", () => {
    isPaused = !isPaused;
    if (activeMode === "js" && jsHandle) {
      if (isPaused) jsHandle.pause();
      else jsHandle.resume();
    }
    updateModeChrome();
  });

  dom.stepOnceBtn.addEventListener("click", () => {
    if (!isPaused) return;
    if (activeMode === "js" && jsHandle) {
      if (hardware.imuStreamActive()) {
        hardware.pumpImuFrame(performance.now() * 0.001, true);
      }
      jsHandle.stepOnce();
    } else if (activeMode === "wasm") {
      stepWasmTick(performance.now());
    }
  });

  // Physical Button Deck + Watch Bezel Side Nubs
  document.querySelectorAll<HTMLElement>("[data-hw-btn]").forEach((btn, idx) => {
    const key = btn.dataset.hwBtn as HwButtonKey | undefined;
    if (!key || !(key in BUTTON_MASKS)) return;
    const sourceId = `ptr-${idx}`;

    btn.addEventListener("pointerdown", (ev) => {
      ev.preventDefault();
      try {
        btn.setPointerCapture(ev.pointerId);
      } catch {
        // ignore synthetic events
      }
      setButtonSource(key, sourceId, true);
    });

    const release = () => setButtonSource(key, sourceId, false);
    btn.addEventListener("pointerup", release);
    btn.addEventListener("pointercancel", release);
    btn.addEventListener("lostpointercapture", release);
  });

  // Keyboard shortcuts (A / B / H / Escape)
  const keyToButton = (ev: KeyboardEvent): HwButtonKey | null => {
    if (ev.metaKey || ev.ctrlKey || ev.altKey) return null;
    const k = ev.key;
    if (k === "a" || k === "A") return "KEY_A";
    if (k === "b" || k === "B") return "KEY_B";
    if (k === "h" || k === "H") return "HOME";
    if (k === "Escape") return "BACK";
    return null;
  };

  window.addEventListener("keydown", (ev) => {
    const target = ev.target as HTMLElement | null;
    if (
      target &&
      (target.tagName === "INPUT" || target.tagName === "TEXTAREA" || target.isContentEditable) &&
      (target as HTMLInputElement).type !== "range" &&
      (target as HTMLInputElement).type !== "checkbox"
    ) {
      return;
    }
    const btnKey = keyToButton(ev);
    if (!btnKey) return;
    ev.preventDefault();
    setButtonSource(btnKey, "kbd", true);
  });

  window.addEventListener("keyup", (ev) => {
    const btnKey = keyToButton(ev);
    if (!btnKey) return;
    ev.preventDefault();
    setButtonSource(btnKey, "kbd", false);
  });

  window.addEventListener("blur", () => releaseAllButtons());

  // IMU Controls
  dom.imuAutoWave.addEventListener("change", () => {
    hardware.setAutoWave(dom.imuAutoWave.checked);
  });

  const updateTiltFromSliders = () => {
    hardware.setTilt(Number(dom.imuTiltX.value), Number(dom.imuTiltY.value));
  };
  dom.imuTiltX.addEventListener("input", updateTiltFromSliders);
  dom.imuTiltY.addEventListener("input", updateTiltFromSliders);

  // PMIC Controls
  dom.pmicBattery.addEventListener("input", () => {
    hardware.setBatteryPct(Number(dom.pmicBattery.value));
  });
  dom.pmicCharging.addEventListener("change", () => {
    hardware.setCharging(dom.pmicCharging.checked);
  });

  // Audio Toggle
  dom.hwAudioToggle.addEventListener("change", () => {
    hardware.setAudioEnabled(dom.hwAudioToggle.checked);
  });

  // DevTools Tabs
  document.querySelectorAll<HTMLButtonElement>(".tab-btn").forEach((tabBtn) => {
    tabBtn.addEventListener("click", () => {
      const targetTab = tabBtn.dataset.tab ?? "model";
      activeTab = targetTab;

      document.querySelectorAll<HTMLButtonElement>(".tab-btn").forEach((b) => {
        const active = b === tabBtn;
        b.classList.toggle("is-active", active);
        b.setAttribute("aria-selected", String(active));
      });

      document.querySelectorAll<HTMLElement>(".tab-panel").forEach((panel) => {
        panel.classList.toggle("is-active", panel.id === `panel-${targetTab}`);
      });

      if (targetTab === "model") refreshModelView(true);
      else if (targetTab === "frame-cost") {
        renderFrameCostTable();
        renderTxLog();
      } else if (targetTab === "ports") {
        renderPortsLog();
      }
    });
  });

  // Copy Model JSON & Clear Ports Log
  dom.copyModelBtn.addEventListener("click", async () => {
    const text = dom.modelJsonView.textContent ?? "";
    try {
      await navigator.clipboard.writeText(text);
      dom.copyModelBtn.textContent = "Copied!";
      window.setTimeout(() => {
        dom.copyModelBtn.textContent = "Copy JSON";
      }, 1200);
    } catch {
      dom.copyModelBtn.textContent = "Copy failed";
      window.setTimeout(() => {
        dom.copyModelBtn.textContent = "Copy JSON";
      }, 1200);
    }
  });

  dom.clearPortsBtn.addEventListener("click", () => {
    hardware.clearPortLogs();
    renderPortsLog();
  });
}

// ---------------------------------------------------------------------------
// Bootstrap
// ---------------------------------------------------------------------------

async function bootstrap(): Promise<void> {
  wireControls();
  renderHardwarePanel();
  try {
    const res = await fetch("./artifacts/styles.json");
    if (res.ok) {
      preloadedStylesJson = await res.text();
      const parsed = JSON.parse(preloadedStylesJson) as {
        images?: Array<{ id: number; path: string }>;
      };
      const tex: Record<string, number> = {};
      if (Array.isArray(parsed.images)) {
        for (const img of parsed.images) {
          tex[img.path] = img.id;
        }
      }
      preloadedTextures = tex;
    }
  } catch (err) {
    console.warn("Failed to preload styles.json:", err);
  }

  installBrowserM5Bridge(
    {
      getTiltX: () => Number(dom.imuTiltX.value) || 0,
      getTiltY: () => Number(dom.imuTiltY.value) || 0,
      isAutoWave: () => dom.imuAutoWave.checked,
      getBatteryPct: () => Number(dom.pmicBattery.value) || 85,
      isCharging: () => dom.pmicCharging.checked,
      onBrightnessChanged: (pct) => {
        dom.pmicBrightnessBar.style.width = `${pct}%`;
        dom.pmicBrightnessVal.textContent = `${pct}%`;
      },
      onVolumeChanged: (pct) => {
        dom.pmicVolumeBar.style.width = `${pct}%`;
        dom.pmicVolumeVal.textContent = `${pct}%`;
      },
      onBeep: () => {
        dom.hwBuzzerLed.classList.add("is-on");
        if (buzzerTimer !== null) window.clearTimeout(buzzerTimer);
        buzzerTimer = window.setTimeout(() => dom.hwBuzzerLed.classList.remove("is-on"), 120);
      },
      onVibe: () => {
        dom.hwVibeLed.classList.add("is-on");
        if (vibeTimer !== null) window.clearTimeout(vibeTimer);
        vibeTimer = window.setTimeout(() => dom.hwVibeLed.classList.remove("is-on"), 120);
      },
      onRequestLog: () => {},
    },
    preloadedTextures,
  );

  void prefetchArtifactSummary();
  mountJsRuntime();
}

void bootstrap();
