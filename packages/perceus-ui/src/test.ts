/**
 * Perceus-UI v1 Testing, Headless Tree Host & Deterministic Tape Replay (`perceus-ui/test`).
 *
 * Matches docs/perceus-ui/programming-model.md Section 15 and
 * docs/perceus-ui/protocol.md (Linear Application Protocol v1).
 */

import {
  __pui_restoreWorkspaces,
  __pui_snapshotWorkspaces,
  assertPlainData,
  clone,
  decode,
  deepFreezePlain,
  encode,
  fnv1a32,
} from "./kernel/codecs";
import {
  NODE_VIEW,
  PRE_FLAG_CHECKPOINT,
  PRE_FLAG_STEP,
  PRE_FLAG_VIEW,
  ROOT_NODE_ID,
  __pui_bootHooks,
} from "./kernel/constants";
import { __pui_flushOps } from "./kernel/cmd_buf";
import {
  type FrameCostMetrics,
  type HostOpEncoding,
  __pui_getFrameCost,
  __pui_setOpEncoding,
  canonicalizeClassNames,
} from "./kernel/host_ops";
import {
  __pui_backspaceActiveInput,
  __pui_setActiveInputText,
  __pui_submitActiveInput,
  __pui_typeIntoActiveInput,
} from "./kernel/input";
import {
  PROP_ID,
  __pui_enableTreeTracking,
  __pui_findNodeByDebugName,
  __pui_getNodeDebugName,
  packTouchWord,
  resolveButtonMask,
} from "./kernel/node_tree";
import {
  type RecordedPortCommand,
  type RecordedPortRequest,
  __pui_clearCommandHistory,
  __pui_fxBeginTx,
  __pui_fxCommitTx,
  __pui_fxRollbackTx,
  __pui_getCommandHistory,
  __pui_getRequestHistory,
  __pui_injectStreamEvent,
  __pui_setPortHooks,
  __pui_setReplaySuppressPorts,
  kernelFxOutlet,
} from "./kernel/ports";
import {
  type RecordedMessage,
  __pui_getDevMessages,
  __pui_setDevMessageLog,
} from "./kernel/queue";
import {
  __pui_resetAllKernelState,
  __pui_withDispatchPhase,
  createDraftProxy,
  createMountedProtocolApp,
} from "./kernel/runtime";
import { __pui_setDuplicateKeyCheck } from "./kernel/lists";
import type {
  AppDefinition,
  HitRect,
  PortImplementation,
  PuiHostUi,
  PuiMountedApp,
  Result,
  SwipeDirection,
  Tx,
} from "./types";

// ---------------------------------------------------------------------------
// 1. Pure Transaction Runner (`run(tx, model, ...args)`, no host required)
// ---------------------------------------------------------------------------

export interface RunResult<S> {
  readonly model: S;
  readonly commands: readonly RecordedPortCommand[];
  readonly requests: readonly RecordedPortRequest[];
}

/**
 * Run a transaction purely against a cloned copy of `model` without mounting a host
 * (`programming-model.md` Section 15).
 */
export function run<S, Args extends unknown[]>(
  transaction: Tx<S, Args>,
  model: NoInfer<S>,
  ...args: NoInfer<Args>
): RunResult<S> {
  const workingCopy = clone(model) as S;
  const wsSnap = __pui_snapshotWorkspaces();
  const prevCmdCount = __pui_getCommandHistory().length;
  const prevReqCount = __pui_getRequestHistory().length;

  const carrier: { active: boolean; value: unknown } = { active: true, value: workingCopy };
  __pui_fxBeginTx();
  try {
    const draft = createDraftProxy(workingCopy, [], carrier);
    transaction.__puiApply(draft, args, kernelFxOutlet);
    assertPlainData(workingCopy, "Model");
    __pui_fxCommitTx();
  } catch (err) {
    __pui_fxRollbackTx();
    __pui_restoreWorkspaces(wsSnap);
    throw err;
  } finally {
    carrier.active = false;
    carrier.value = null;
  }

  const commands = __pui_getCommandHistory().slice(prevCmdCount);
  const requests = __pui_getRequestHistory().slice(prevReqCount);
  return {
    model: deepFreezePlain(workingCopy),
    commands,
    requests,
  };
}

// ---------------------------------------------------------------------------
// 2. Deterministic In-Memory Retained Headless Scene Tree Host (`PuiHostUi`)
// ---------------------------------------------------------------------------

export interface SceneNodeSnapshot {
  readonly id: number;
  readonly type: number;
  readonly parent: number;
  readonly styleId: number;
  readonly styleClass: string;
  readonly text: string;
  readonly imageTexture: number;
  readonly focused: boolean;
  readonly active: boolean;
  readonly debugName?: string;
  readonly props: Readonly<Record<number, number>>;
  readonly children: readonly SceneNodeSnapshot[];
}

interface InternalTreeNode {
  readonly id: number;
  readonly type: number;
  parent: number;
  destroyed: boolean;
  styleId: number;
  text: string;
  imageTexture: number;
  active: boolean;
  readonly props: Map<number, number>;
  readonly children: number[];
}

export interface HeadlessTreeHost {
  readonly ui: PuiHostUi & { readonly __pui_testHarness: true };
  getMountedApp<M>(): PuiMountedApp<M> | null;
  snapshotNode(id?: number): SceneNodeSnapshot | null;
  collectVisibleText(id?: number): string;
  checksum(): number;
  liveNodeCount(): number;
  findNodeId(query: string): number;
  findAllNodeIds(query: string): number[];
  dumpTree(): string;
}

export function createHeadlessTreeHost(options?: {
  readonly viewport?: { readonly w: number; readonly h: number };
  readonly tickHz?: number;
  readonly ports?: Record<string, PortImplementation>;
  readonly buttons?: Readonly<Record<string, number>>;
  readonly textures?: Record<string, number>;
}): HeadlessTreeHost {
  const viewport = options?.viewport ?? { w: 466, h: 466 };
  const tickHz = options?.tickHz ?? 60;

  let nextNodeId = 2;
  let focusedId = 0;
  let mountedApp: PuiMountedApp<any> | null = null;

  const nodes = new Map<number, InternalTreeNode>();
  const styleToId = new Map<string, number>();
  const idToStyle = new Map<number, string>();
  let nextStyleId = 1;

  // Root node id = 1 is pre-created by the host (`protocol.md` Section 1)
  nodes.set(ROOT_NODE_ID, {
    id: ROOT_NODE_ID,
    type: NODE_VIEW,
    parent: 0,
    destroyed: false,
    styleId: -1,
    text: "",
    imageTexture: -1,
    active: false,
    props: new Map(),
    children: [],
  });

  const requireLiveNode = (id: number, opName: string): InternalTreeNode => {
    const n = nodes.get(id);
    if (!n || n.destroyed) {
      throw new Error(`HeadlessTreeHost.${opName}: invalid or destroyed node handle ${id}`);
    }
    return n;
  };

  const destroySubtree = (id: number): void => {
    const n = nodes.get(id);
    if (!n || n.destroyed) return;
    if (n.parent > 0) {
      const p = nodes.get(n.parent);
      if (p) {
        const idx = p.children.indexOf(id);
        if (idx >= 0) p.children.splice(idx, 1);
      }
      n.parent = 0;
    }
    const kids = n.children.slice();
    n.children.length = 0;
    for (let i = 0; i < kids.length; i++) {
      destroySubtree(kids[i]!);
    }
    if (focusedId === id) focusedId = 0;
    n.destroyed = true;
    nodes.delete(id);
  };

  const isAttachedToRoot = (id: number): boolean => {
    let cur = id;
    let guard = 0;
    while (cur > 0 && guard < 128) {
      if (cur === ROOT_NODE_ID) return true;
      const n = nodes.get(cur);
      if (!n || n.destroyed) return false;
      cur = n.parent;
      guard += 1;
    }
    return false;
  };

  const computeNodeBounds = (id: number): HitRect | null => {
    const n = nodes.get(id);
    if (!n || n.destroyed) return null;
    if (id === ROOT_NODE_ID) {
      return { x: 0, y: 0, w: viewport.w, h: viewport.h };
    }
    const w = n.props.get(PROP_ID.width) ?? 180;
    const h = n.props.get(PROP_ID.height) ?? 32;
    const x = (n.props.get(PROP_ID.insetL) ?? 0) + (n.props.get(PROP_ID.translateX) ?? 0);
    const y = (n.props.get(PROP_ID.insetT) ?? 0) + (n.props.get(PROP_ID.translateY) ?? 0);
    return {
      x,
      y,
      w: w > 0 ? w : viewport.w,
      h: h > 0 ? h : 32,
    };
  };

  const snapshotNode = (id = ROOT_NODE_ID): SceneNodeSnapshot | null => {
    const n = nodes.get(id);
    if (!n || n.destroyed) return null;
    const propsObj: Record<number, number> = {};
    const sortedKeys = Array.from(n.props.keys()).sort((a, b) => a - b);
    for (let i = 0; i < sortedKeys.length; i++) {
      const k = sortedKeys[i]!;
      propsObj[k] = n.props.get(k)!;
    }
    const childrenSnaps: SceneNodeSnapshot[] = [];
    for (let i = 0; i < n.children.length; i++) {
      const childSnap = snapshotNode(n.children[i]!);
      if (childSnap) childrenSnaps.push(childSnap);
    }
    return {
      id: n.id,
      type: n.type,
      parent: n.parent,
      styleId: n.styleId,
      styleClass: n.styleId >= 0 ? (idToStyle.get(n.styleId) ?? `#${n.styleId}`) : "",
      text: n.text,
      imageTexture: n.imageTexture,
      focused: focusedId === n.id,
      active: n.active,
      debugName: __pui_getNodeDebugName(n.id),
      props: propsObj,
      children: childrenSnaps,
    };
  };

  const collectTextParts = (id: number, out: string[]): void => {
    const n = nodes.get(id);
    if (!n || n.destroyed) return;
    // Skip display:none nodes (`PROP_ID.display === 1`)
    if (n.props.get(PROP_ID.display) === 1) return;
    if (n.text.length > 0) {
      out.push(n.text);
    }
    for (let i = 0; i < n.children.length; i++) {
      collectTextParts(n.children[i]!, out);
    }
  };

  const serializeForChecksum = (id: number, parts: string[]): void => {
    const n = nodes.get(id);
    if (!n || n.destroyed) return;
    const cls = n.styleId >= 0 ? (idToStyle.get(n.styleId) ?? `s:${n.styleId}`) : "";
    let propStr = "";
    if (n.props.size > 0) {
      const keys = Array.from(n.props.keys()).sort((a, b) => a - b);
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i]!;
        const v = n.props.get(k)!;
        const normV = Object.is(v, -0) ? 0 : Math.round(v * 1000) / 1000;
        propStr += `${k}=${normV};`;
      }
    }
    parts.push(
      `(${n.type}|${cls}|${propStr}|${JSON.stringify(n.text)}|${n.imageTexture}|${focusedId === n.id ? 1 : 0}|${n.active ? 1 : 0}[`,
    );
    for (let i = 0; i < n.children.length; i++) {
      serializeForChecksum(n.children[i]!, parts);
    }
    parts.push("])");
  };

  const countAttached = (id: number): number => {
    const n = nodes.get(id);
    if (!n || n.destroyed) return 0;
    let total = 1;
    for (let i = 0; i < n.children.length; i++) {
      total += countAttached(n.children[i]!);
    }
    return total;
  };

  const findAllNodeIds = (query: string): number[] => {
    const matches: number[] = [];
    const byDebug = __pui_findNodeByDebugName(query);
    if (byDebug > 0 && isAttachedToRoot(byDebug)) {
      matches.push(byDebug);
    }

    const walk = (id: number, exactOnly: boolean): void => {
      const n = nodes.get(id);
      if (!n || n.destroyed) return;
      if (__pui_getNodeDebugName(id) === query && !matches.includes(id)) {
        matches.push(id);
      }
      if (n.text.length > 0) {
        const hit = exactOnly ? n.text === query : n.text.includes(query);
        if (hit && !matches.includes(id)) {
          matches.push(id);
        }
      }
      for (let i = 0; i < n.children.length; i++) {
        walk(n.children[i]!, exactOnly);
      }
    };

    walk(ROOT_NODE_ID, true);
    if (matches.length === 0) {
      walk(ROOT_NODE_ID, false);
    }
    return matches;
  };

  const ui: PuiHostUi & { readonly __pui_testHarness: true } = {
    __pui_testHarness: true,
    __viewport: viewport,
    __tickHz: tickHz,
    __pui_ports: options?.ports ?? {},
    __pui_textures: options?.textures ?? {},
    __buttons: options?.buttons,

    __styleId(classString: string): number {
      const canonical = canonicalizeClassNames(classString);
      if (canonical.length === 0) return -1;
      let id = styleToId.get(canonical);
      if (id === undefined) {
        id = nextStyleId++;
        styleToId.set(canonical, id);
        idToStyle.set(id, canonical);
      }
      return id;
    },

    __pui_mount<M>(app: PuiMountedApp<M>): void {
      if (app.version !== 1) {
        throw new Error(`Unsupported Linear Application Protocol version: ${app.version}`);
      }
      mountedApp = app;
    },

    createNode(type: number): number {
      const id = nextNodeId++;
      nodes.set(id, {
        id,
        type,
        parent: 0,
        destroyed: false,
        styleId: -1,
        text: "",
        imageTexture: -1,
        active: false,
        props: new Map(),
        children: [],
      });
      return id;
    },

    destroyNode(id: number): void {
      if (id === ROOT_NODE_ID) {
        throw new Error("HeadlessTreeHost.destroyNode: cannot destroy root node 1");
      }
      destroySubtree(id);
    },

    insertBefore(parent: number, child: number, anchor: number): void {
      const pNode = requireLiveNode(parent, "insertBefore(parent)");
      const cNode = requireLiveNode(child, "insertBefore(child)");
      if (parent === child) {
        throw new Error("HeadlessTreeHost.insertBefore: node cannot be parent of itself");
      }

      // Detach from previous parent if already attached (DOM move semantics)
      if (cNode.parent > 0) {
        const oldParent = nodes.get(cNode.parent);
        if (oldParent) {
          const oldIdx = oldParent.children.indexOf(child);
          if (oldIdx >= 0) oldParent.children.splice(oldIdx, 1);
        }
      }

      cNode.parent = parent;
      if (anchor === 0) {
        pNode.children.push(child);
        return;
      }
      const anchorIdx = pNode.children.indexOf(anchor);
      if (anchorIdx === -1) {
        pNode.children.push(child);
      } else {
        pNode.children.splice(anchorIdx, 0, child);
      }
    },

    removeChild(parent: number, child: number): void {
      const pNode = requireLiveNode(parent, "removeChild(parent)");
      const cNode = nodes.get(child);
      if (!cNode || cNode.destroyed) return;
      const idx = pNode.children.indexOf(child);
      if (idx >= 0) {
        pNode.children.splice(idx, 1);
        cNode.parent = 0;
      }
    },

    setStyle(id: number, styleId: number): void {
      const n = requireLiveNode(id, "setStyle");
      n.styleId = styleId;
    },

    setProp(id: number, propId: number, value: number): void {
      const n = requireLiveNode(id, "setProp");
      n.props.set(propId, value);
    },

    setText(id: number, text: string): void {
      const n = requireLiveNode(id, "setText");
      n.text = text;
    },

    replaceText(id: number, text: string): void {
      const n = requireLiveNode(id, "replaceText");
      n.text = text;
    },

    setImage(id: number, texture: number): void {
      const n = requireLiveNode(id, "setImage");
      n.imageTexture = texture;
    },

    setFocus(id: number): void {
      if (id === 0) {
        focusedId = 0;
        return;
      }
      requireLiveNode(id, "setFocus");
      focusedId = id;
    },

    setActive(id: number, on: number): void {
      const n = nodes.get(id);
      if (!n || n.destroyed) return;
      n.active = on !== 0;
    },

    hitTest(x: number, y: number): number {
      // Paint-order reverse walk returning deepest matching node
      const hitWalk = (id: number): number => {
        const n = nodes.get(id);
        if (!n || n.destroyed || n.props.get(PROP_ID.display) === 1) return 0;
        for (let i = n.children.length - 1; i >= 0; i--) {
          const childHit = hitWalk(n.children[i]!);
          if (childHit > 0) return childHit;
        }
        if (n.props.get(PROP_ID.hitPass) === 1 || id === ROOT_NODE_ID) return 0;
        const b = computeNodeBounds(id);
        if (b && x >= b.x && x <= b.x + b.w && y >= b.y && y <= b.y + b.h) {
          return id;
        }
        return 0;
      };
      return hitWalk(ROOT_NODE_ID);
    },

    hitTestBounds(x: number, y: number): number {
      return ui.hitTest(x, y);
    },

    measureText(text: string, fontSlot: number): number {
      const charW = fontSlot >= 14 ? 22 : fontSlot >= 7 ? 9 : 8;
      return text.length * charW;
    },

    getNodeBounds(id: number): HitRect | null {
      return computeNodeBounds(id);
    },
  };

  return {
    ui,
    getMountedApp: () => mountedApp,
    snapshotNode,
    collectVisibleText(id = ROOT_NODE_ID): string {
      const parts: string[] = [];
      collectTextParts(id, parts);
      return parts.join(" ");
    },
    checksum(): number {
      const parts: string[] = [];
      serializeForChecksum(ROOT_NODE_ID, parts);
      return fnv1a32(parts.join(""));
    },
    liveNodeCount(): number {
      return countAttached(ROOT_NODE_ID);
    },
    findNodeId(query: string): number {
      const all = findAllNodeIds(query);
      return all.length > 0 ? all[0]! : 0;
    },
    findAllNodeIds,
    dumpTree(): string {
      const lines: string[] = [];
      const walk = (id: number, depth: number): void => {
        const n = nodes.get(id);
        if (!n || n.destroyed) return;
        const indent = "  ".repeat(depth);
        const dbg = __pui_getNodeDebugName(id);
        const cls = n.styleId >= 0 ? (idToStyle.get(n.styleId) ?? `#${n.styleId}`) : "";
        lines.push(
          `${indent}[#${id} type=${n.type}${dbg ? ` name="${dbg}"` : ""}${cls ? ` class="${cls}"` : ""}${n.text ? ` text=${JSON.stringify(n.text)}` : ""}]`,
        );
        for (let i = 0; i < n.children.length; i++) {
          walk(n.children[i]!, depth + 1);
        }
      };
      walk(ROOT_NODE_ID, 0);
      return lines.join("\n");
    },
  };
}

// ---------------------------------------------------------------------------
// 3. Deterministic Input Tape & `mountTest(app, options?)` / `replay(app, tape)`
// ---------------------------------------------------------------------------

export type TapeAction =
  | {
      readonly kind: "tick";
      readonly tick: number;
      readonly buttons: number;
      readonly touches: readonly number[] | null;
      readonly hits: readonly number[] | null;
    }
  | {
      readonly kind: "ime";
      readonly op: "type" | "replace" | "backspace" | "submit";
      readonly text?: string;
    }
  | {
      readonly kind: "deliver";
      readonly requestId: number;
      readonly ok: boolean;
      readonly value: unknown;
    }
  | {
      readonly kind: "stream";
      readonly port: string;
      readonly op: string;
      readonly payload: unknown;
    };

export interface FrameChecksumEntry {
  readonly tick: number;
  readonly checksum: number;
  readonly modelEncoded?: string;
}

export interface ReplayTape {
  readonly version: 1;
  readonly schema: string;
  readonly viewport: { readonly w: number; readonly h: number };
  readonly tickHz: number;
  readonly initialChecksum: number;
  readonly initialModelEncoded?: string;
  readonly actions: readonly TapeAction[];
  readonly frameChecksums: readonly FrameChecksumEntry[];
  readonly finalChecksum: number;
  readonly finalModelEncoded: string;
}

export interface MountTestOptions {
  readonly ports?: Record<string, PortImplementation>;
  readonly viewport?: { readonly w: number; readonly h: number };
  readonly tickHz?: number;
  readonly buttons?: Readonly<Record<string, number>>;
  readonly textures?: Record<string, number>;
  readonly encoding?: HostOpEncoding;
  readonly suppressPorts?: boolean;
  readonly autoVerifyReplay?: boolean;
}

export interface SceneInspector {
  root(): SceneNodeSnapshot | null;
  nodeCount(): number;
  checksum(): number;
  dump(): string;
}

export interface TestApp<M> {
  press(target: string | number | { readonly x: number; readonly y: number }): this;
  longPress(target: string | number, holdMs?: number): this;
  pan(
    target: string | number,
    coords: {
      readonly fromX?: number;
      readonly fromY?: number;
      readonly toX: number;
      readonly toY: number;
      readonly steps?: number;
    },
  ): this;
  swipe(target: string | number, direction: SwipeDirection, distancePx?: number): this;
  type(text: string, options?: { readonly replace?: boolean }): this;
  backspace(count?: number): this;
  submit(): this;
  button(
    name: string,
    edge?: "press" | "release" | "click" | "hold" | "down" | "up",
  ): this;
  advance(ms: number): this;
  tick(frames?: number): this;
  deliver(
    requestId: number,
    result:
      | Result<any, any>
      | { readonly ok: boolean; readonly value?: unknown; readonly error?: unknown },
  ): this;
  emitStream(portName: string, op: string, payload: unknown): this;
  text(): string;
  find(query: string): SceneNodeSnapshot | null;
  findAll(query: string): readonly SceneNodeSnapshot[];
  model(): M;
  commands(): readonly RecordedPortCommand[];
  requests(): readonly RecordedPortRequest[];
  messages(): readonly RecordedMessage[];
  frameCost(): Readonly<FrameCostMetrics>;
  idleFramesSkipped(): number;
  currentTick(): number;
  nextWakeTick(): number;
  scene(): SceneInspector;
  tape(): ReplayTape;
  verifyReplay(): ReplayResult<M>;
}

const pendingTestVerifications: Array<() => void> = [];
let beforeExitHookInstalled = false;

/**
 * Drain and execute automatic Layer 7 tape self-replays for all active `mountTest`
 * harnesses (`programming-model.md` Section 15). Invoked automatically when a test
 * finishes (`qjsc ui test`, `beforeExit`, or before the next `mountTest`).
 */
export function __pui_verifyMountedTests(): void {
  const queue = pendingTestVerifications.splice(0, pendingTestVerifications.length);
  for (let i = 0; i < queue.length; i++) {
    queue[i]!();
  }
}

function ensureAutoVerifyExitHook(): void {
  if (beforeExitHookInstalled) return;
  const proc = (globalThis as { process?: { on?: (ev: string, cb: () => void) => void } }).process;
  if (proc && typeof proc.on === "function") {
    beforeExitHookInstalled = true;
    proc.on("beforeExit", () => {
      __pui_verifyMountedTests();
    });
  }
}

export function mountTest<M>(
  app: AppDefinition<M> | PuiMountedApp<M>,
  options: MountTestOptions = {},
): TestApp<M> {
  // Verify any completed previous test's `mountTest` session before resetting kernel state!
  if (pendingTestVerifications.length > 0) {
    __pui_verifyMountedTests();
  }
  ensureAutoVerifyExitHook();

  const host = createHeadlessTreeHost({
    viewport: options.viewport,
    tickHz: options.tickHz,
    ports: options.ports,
    buttons: options.buttons,
    textures: options.textures,
  });

  globalThis.ui = host.ui;
  __pui_enableTreeTracking();
  __pui_setDuplicateKeyCheck(true);
  __pui_resetAllKernelState();
  __pui_setDevMessageLog(true);
  const encMode = options.encoding ?? "direct";
  __pui_setOpEncoding(encMode);
  __pui_bootHooks.flushOps = encMode === "buffer" ? __pui_flushOps : undefined;
  __pui_setReplaySuppressPorts(Boolean(options.suppressPorts));
  __pui_clearCommandHistory();

  const tapeActions: TapeAction[] = [];
  const frameChecksums: FrameChecksumEntry[] = [];
  let pendingAsyncActivity = false;

  const mounted: PuiMountedApp<M> =
    (app as AppDefinition<M>).__puiApp === true
      ? createMountedProtocolApp(app as AppDefinition<M>)
      : (app as PuiMountedApp<M>);

  // Hook deliveries & stream events so async port responses are captured onto the tape!
  __pui_setPortHooks(
    (app as AppDefinition<M>).__puiApp === true
      ? ((err) =>
          (app as AppDefinition<M>).config.onError?.(err, { phase: "port", recovered: true }))
      : null,
    (reqId, ok, val) => {
      pendingAsyncActivity = true;
      tapeActions.push({ kind: "deliver", requestId: reqId, ok, value: val });
    },
    (portName, op, payload) => {
      pendingAsyncActivity = true;
      tapeActions.push({ kind: "stream", port: portName, op, payload });
    },
  );

  host.ui.__pui_mount(mounted);

  // Protocol v1 Mount Sequence (`protocol.md` Section 3):
  // 1. init -> 2. view(root) -> 3. checkpoint(root) -> 4. wake = post()
  let linearRoot: M = mounted.init();
  mounted.view(linearRoot);
  mounted.checkpoint(linearRoot);
  let wakeTick = mounted.post();

  const canonicalModelEncoded = (): string =>
    encode(mounted.decode(mounted.encode(linearRoot)));

  const initialChecksum = host.checksum();
  const initialModelEncoded = canonicalModelEncoded();
  let tickCursor = 0;
  let heldButtonsMask = 0;
  let skippedIdleFrames = 0;
  let selfReplayVerified = false;

  const runSingleTick = (
    buttons: number,
    touches: Uint32Array | null,
    hits: Int32Array | null,
    forceEnter = false,
  ): void => {
    selfReplayVerified = false;
    tickCursor += 1;
    const t = tickCursor;

    const hasInput =
      buttons !== 0 ||
      heldButtonsMask !== 0 ||
      (touches !== null && touches.length > 0) ||
      pendingAsyncActivity ||
      forceEnter;

    // Protocol v1 Idle Frame Skip (`protocol.md` Section 3):
    // "If there is no input and `t` is before `wake`, the host does nothing."
    if (!hasInput && (wakeTick === -1 || t < wakeTick)) {
      skippedIdleFrames += 1;
      tapeActions.push({
        kind: "tick",
        tick: t,
        buttons,
        touches: null,
        hits: null,
      });
      frameChecksums.push({
        tick: t,
        checksum: host.checksum(),
        modelEncoded: canonicalModelEncoded(),
      });
      return;
    }

    pendingAsyncActivity = false;
    tapeActions.push({
      kind: "tick",
      tick: t,
      buttons,
      touches: touches ? Array.from(touches) : null,
      hits: hits ? Array.from(hits) : null,
    });

    const flags = mounted.pre(t, buttons, touches, hits);
    if ((flags & PRE_FLAG_STEP) !== 0) {
      try {
        linearRoot = mounted.step(linearRoot);
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        linearRoot = mounted.recover(msg);
        mounted.view(linearRoot);
      }
    }
    if ((flags & (PRE_FLAG_STEP | PRE_FLAG_VIEW)) !== 0) {
      mounted.view(linearRoot);
    }
    if ((flags & PRE_FLAG_CHECKPOINT) !== 0) {
      mounted.checkpoint(linearRoot);
    }
    wakeTick = mounted.post();
    frameChecksums.push({
      tick: t,
      checksum: host.checksum(),
      modelEncoded: canonicalModelEncoded(),
    });
  };

  const resolveTargetNodeId = (
    target: string | number | { readonly x: number; readonly y: number },
  ): { nodeId: number; x: number; y: number } => {
    if (typeof target === "object") {
      const hit = host.ui.hitTest(target.x, target.y);
      return { nodeId: hit, x: target.x, y: target.y };
    }
    if (typeof target === "number") {
      const b = host.ui.getNodeBounds?.(target) ?? { x: 20, y: 20, w: 40, h: 24 };
      return { nodeId: target, x: b.x + Math.floor(b.w / 2), y: b.y + Math.floor(b.h / 2) };
    }
    const nid = host.findNodeId(target);
    if (nid <= 0) {
      throw new Error(
        `Perceus-UI mountTest: could not find node matching "${target}".\nCurrent scene:\n${host.dumpTree()}`,
      );
    }
    const b = host.ui.getNodeBounds?.(nid) ?? { x: 20, y: 20, w: 40, h: 24 };
    return { nodeId: nid, x: b.x + Math.floor(b.w / 2), y: b.y + Math.floor(b.h / 2) };
  };

  const harness: TestApp<M> = {
    press(target) {
      const { nodeId, x, y } = resolveTargetNodeId(target);
      const downTouches = new Uint32Array([packTouchWord(0, x, y)]);
      const downHits = new Int32Array([nodeId]);
      runSingleTick(heldButtonsMask, downTouches, downHits, true);
      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    longPress(target, holdMs = 550) {
      const { nodeId, x, y } = resolveTargetNodeId(target);
      const downTouches = new Uint32Array([packTouchWord(0, x, y)]);
      const downHits = new Int32Array([nodeId]);
      const tickMs = 1000 / host.ui.__tickHz;
      const holdTicks = Math.max(2, Math.ceil(holdMs / tickMs) + 1);
      for (let i = 0; i < holdTicks; i++) {
        runSingleTick(heldButtonsMask, downTouches, downHits, true);
      }
      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    pan(target, coords) {
      const resolved = resolveTargetNodeId(target);
      const startX = coords.fromX ?? resolved.x;
      const startY = coords.fromY ?? resolved.y;
      const steps = Math.max(2, coords.steps ?? 4);
      const hitArr = new Int32Array([resolved.nodeId]);

      runSingleTick(
        heldButtonsMask,
        new Uint32Array([packTouchWord(0, startX, startY)]),
        hitArr,
        true,
      );

      for (let s = 1; s <= steps; s++) {
        const ratio = s / steps;
        const cx = Math.round(startX + (coords.toX - startX) * ratio);
        const cy = Math.round(startY + (coords.toY - startY) * ratio);
        runSingleTick(
          heldButtonsMask,
          new Uint32Array([packTouchWord(0, cx, cy)]),
          hitArr,
          true,
        );
      }

      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    swipe(target, direction, distancePx = 96) {
      const vp = host.ui.__viewport;
      const resolved = resolveTargetNodeId(target);
      const startX = Math.max(120, Math.min(vp.w - 120, resolved.x || Math.floor(vp.w / 2)));
      const startY = Math.max(120, Math.min(vp.h - 120, resolved.y || Math.floor(vp.h / 2)));
      const dx =
        direction === "right" ? distancePx : direction === "left" ? -distancePx : 0;
      const dy =
        direction === "down" ? distancePx : direction === "up" ? -distancePx : 0;
      return this.pan(resolved.nodeId, {
        fromX: startX,
        fromY: startY,
        toX: startX + dx,
        toY: startY + dy,
        steps: 3,
      });
    },

    type(text, opts) {
      const replace = Boolean(opts?.replace);
      tapeActions.push({ kind: "ime", op: replace ? "replace" : "type", text });
      __pui_withDispatchPhase(() => {
        if (replace) {
          __pui_setActiveInputText(text);
        } else {
          __pui_typeIntoActiveInput(text);
        }
      });
      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    backspace(count = 1) {
      for (let i = 0; i < count; i++) {
        tapeActions.push({ kind: "ime", op: "backspace" });
        __pui_withDispatchPhase(() => {
          __pui_backspaceActiveInput();
        });
        runSingleTick(heldButtonsMask, null, null, true);
      }
      return this;
    },

    submit() {
      tapeActions.push({ kind: "ime", op: "submit" });
      __pui_withDispatchPhase(() => {
        __pui_submitActiveInput();
      });
      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    button(name, edge = "press") {
      const mask = resolveButtonMask(name, host.ui.__buttons);
      if (edge === "down") {
        heldButtonsMask |= mask;
        runSingleTick(heldButtonsMask, null, null, true);
        return this;
      }
      if (edge === "up" || edge === "release") {
        if ((heldButtonsMask & mask) === 0) {
          // If not already held, press for 1 frame then release so a release transition occurs
          runSingleTick(heldButtonsMask | mask, null, null, true);
        }
        heldButtonsMask &= ~mask;
        runSingleTick(heldButtonsMask, null, null, true);
        return this;
      }
      if (edge === "hold") {
        const tickMs = 1000 / host.ui.__tickHz;
        const holdTicks = Math.max(2, Math.ceil(550 / tickMs) + 1);
        for (let i = 0; i < holdTicks; i++) {
          runSingleTick(heldButtonsMask | mask, null, null, true);
        }
        runSingleTick(heldButtonsMask, null, null, true);
        return this;
      }
      // "press" or "click": down frame + up frame
      runSingleTick(heldButtonsMask | mask, null, null, true);
      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    advance(ms) {
      if (ms <= 0) return this;
      const tickMs = 1000 / host.ui.__tickHz;
      const frames = Math.max(1, Math.round(ms / tickMs));
      for (let i = 0; i < frames; i++) {
        runSingleTick(heldButtonsMask, null, null, false);
      }
      return this;
    },

    tick(frames = 1) {
      const count = Math.max(1, frames);
      for (let i = 0; i < count; i++) {
        runSingleTick(heldButtonsMask, null, null, true);
      }
      return this;
    },

    deliver(requestId, result) {
      const ok = result.ok;
      const val = ok ? (result as any).value : (result as any).error;
      mounted.deliver(requestId, ok, val);
      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    emitStream(portName, op, payload) {
      __pui_injectStreamEvent(portName, op, payload);
      runSingleTick(heldButtonsMask, null, null, true);
      return this;
    },

    text() {
      return host.collectVisibleText();
    },

    find(query) {
      const nid = host.findNodeId(query);
      return nid > 0 ? host.snapshotNode(nid) : null;
    },

    findAll(query) {
      const ids = host.findAllNodeIds(query);
      const out: SceneNodeSnapshot[] = [];
      for (let i = 0; i < ids.length; i++) {
        const snap = host.snapshotNode(ids[i]!);
        if (snap) out.push(snap);
      }
      return out;
    },

    model(): M {
      // Never leak the live linear root (`programming-model.md` Section 15)
      const encoded = mounted.encode(linearRoot);
      return mounted.decode(encoded);
    },

    commands() {
      return __pui_getCommandHistory();
    },

    requests() {
      return __pui_getRequestHistory();
    },

    messages() {
      return __pui_getDevMessages();
    },

    frameCost() {
      return __pui_getFrameCost();
    },

    idleFramesSkipped() {
      return skippedIdleFrames;
    },

    currentTick() {
      return tickCursor;
    },

    nextWakeTick() {
      return wakeTick;
    },

    scene(): SceneInspector {
      return {
        root: () => host.snapshotNode(ROOT_NODE_ID),
        nodeCount: () => host.liveNodeCount(),
        checksum: () => host.checksum(),
        dump: () => host.dumpTree(),
      };
    },

    tape(): ReplayTape {
      return {
        version: 1,
        schema: mounted.schema,
        viewport: host.ui.__viewport,
        tickHz: host.ui.__tickHz,
        initialChecksum,
        initialModelEncoded,
        actions: tapeActions.slice(),
        frameChecksums: frameChecksums.slice(),
        finalChecksum: host.checksum(),
        finalModelEncoded: canonicalModelEncoded(),
      };
    },

    verifyReplay(): ReplayResult<M> {
      selfReplayVerified = true;
      return replay(app, harness.tape(), {
        encoding: options.encoding,
        strictChecksums: true,
      });
    },
  };

  if ((app as AppDefinition<M>).__puiApp === true && options.autoVerifyReplay !== false) {
    pendingTestVerifications.push(() => {
      if (!selfReplayVerified) {
        harness.verifyReplay();
      }
    });
  }

  return harness;
}

// ---------------------------------------------------------------------------
// 4. Deterministic Frame-by-Frame Tape Replay (`replay(app, tape, options?)`)
// ---------------------------------------------------------------------------

export interface ReplayResult<M> {
  readonly app: TestApp<M>;
  readonly frameChecksums: readonly FrameChecksumEntry[];
  readonly finalChecksum: number;
  readonly finalModel: M;
  readonly matchedAllFrames: boolean;
}

/**
 * Replay a recorded `ReplayTape` frame by frame with all ports suppressed
 * (`programming-model.md` Section 10.3 & `quality-and-tooling.md` Section 5 Layer 7).
 */
export function replay<M>(
  app: AppDefinition<M> | PuiMountedApp<M>,
  tape: ReplayTape,
  options?: { readonly encoding?: HostOpEncoding; readonly strictChecksums?: boolean },
): ReplayResult<M> {
  const host = createHeadlessTreeHost({
    viewport: tape.viewport,
    tickHz: tape.tickHz,
  });

  globalThis.ui = host.ui;
  __pui_enableTreeTracking();
  __pui_setDuplicateKeyCheck(true);
  __pui_resetAllKernelState();
  __pui_setOpEncoding(options?.encoding ?? "direct");
  __pui_setReplaySuppressPorts(true);
  __pui_setPortHooks(null, null, null);
  __pui_clearCommandHistory();

  const mounted: PuiMountedApp<M> =
    (app as AppDefinition<M>).__puiApp === true
      ? createMountedProtocolApp(app as AppDefinition<M>)
      : (app as PuiMountedApp<M>);

  host.ui.__pui_mount(mounted);

  let root: M = mounted.init();
  mounted.view(root);
  mounted.checkpoint(root);
  let wakeTick = mounted.post();

  const encodeRootCanonical = (): string =>
    encode(mounted.decode(mounted.encode(root)));

  const strict = options?.strictChecksums !== false;
  const initCs = host.checksum();
  const initModEnc = encodeRootCanonical();
  if (strict && initCs !== tape.initialChecksum) {
    throw new Error(
      `Replay initial checksum mismatch: expected 0x${tape.initialChecksum.toString(16)}, got 0x${initCs.toString(16)}`,
    );
  }
  if (
    strict &&
    tape.initialModelEncoded !== undefined &&
    initModEnc !== tape.initialModelEncoded
  ) {
    throw new Error(
      `Replay initial model mismatch: expected ${tape.initialModelEncoded}, got ${initModEnc}`,
    );
  }

  const replayedChecksums: FrameChecksumEntry[] = [];
  let matchedAll =
    initCs === tape.initialChecksum &&
    (tape.initialModelEncoded === undefined || initModEnc === tape.initialModelEncoded);
  let pendingInjection = false;
  let frameIdx = 0;

  for (let i = 0; i < tape.actions.length; i++) {
    const act = tape.actions[i]!;
    if (act.kind === "deliver") {
      pendingInjection = true;
      mounted.deliver(act.requestId, act.ok, act.value);
    } else if (act.kind === "stream") {
      pendingInjection = true;
      __pui_injectStreamEvent(act.port, act.op, act.payload);
    } else if (act.kind === "ime") {
      pendingInjection = true;
      __pui_withDispatchPhase(() => {
        if (act.op === "type") __pui_typeIntoActiveInput(act.text ?? "");
        else if (act.op === "replace") __pui_setActiveInputText(act.text ?? "");
        else if (act.op === "backspace") __pui_backspaceActiveInput();
        else if (act.op === "submit") __pui_submitActiveInput();
      });
    } else if (act.kind === "tick") {
      const touches = act.touches ? new Uint32Array(act.touches) : null;
      const hits = act.hits ? new Int32Array(act.hits) : null;
      const hasInput =
        act.buttons !== 0 ||
        (touches !== null && touches.length > 0) ||
        pendingInjection;

      if (!hasInput && (wakeTick === -1 || act.tick < wakeTick)) {
        // Skip idle tick identically to recording host
      } else {
        pendingInjection = false;
        const flags = mounted.pre(act.tick, act.buttons, touches, hits);
        if ((flags & PRE_FLAG_STEP) !== 0) {
          try {
            root = mounted.step(root);
          } catch (err) {
            const msg = err instanceof Error ? err.message : String(err);
            root = mounted.recover(msg);
            mounted.view(root);
          }
        }
        if ((flags & (PRE_FLAG_STEP | PRE_FLAG_VIEW)) !== 0) {
          mounted.view(root);
        }
        if ((flags & PRE_FLAG_CHECKPOINT) !== 0) {
          mounted.checkpoint(root);
        }
        wakeTick = mounted.post();
      }

      const cs = host.checksum();
      const modEnc = encodeRootCanonical();
      replayedChecksums.push({ tick: act.tick, checksum: cs, modelEncoded: modEnc });
      const expected = tape.frameChecksums[frameIdx];
      if (expected) {
        if (expected.checksum !== cs) {
          matchedAll = false;
          if (strict) {
            throw new Error(
              `Replay checksum mismatch at tick ${act.tick}: expected 0x${expected.checksum.toString(16)}, got 0x${cs.toString(16)}`,
            );
          }
        }
        if (expected.modelEncoded !== undefined && expected.modelEncoded !== modEnc) {
          matchedAll = false;
          if (strict) {
            throw new Error(
              `Replay model mismatch at tick ${act.tick}: expected ${expected.modelEncoded}, got ${modEnc}`,
            );
          }
        }
      }
      frameIdx += 1;
    }
  }

  const finalChecksum = host.checksum();
  const finalEncoded = encode(mounted.decode(mounted.encode(root)));
  if (finalChecksum !== tape.finalChecksum || finalEncoded !== tape.finalModelEncoded) {
    matchedAll = false;
    if (strict) {
      throw new Error(
        `Replay final state mismatch: checksum 0x${finalChecksum.toString(16)} vs 0x${tape.finalChecksum.toString(16)}`,
      );
    }
  }

  const finalModel = decode<M>(finalEncoded) as M;
  // Wrap final state into a read-only TestApp view
  const dummyApp = {
    text: () => host.collectVisibleText(),
    find: (q: string) => {
      const id = host.findNodeId(q);
      return id > 0 ? host.snapshotNode(id) : null;
    },
    findAll: (q: string) =>
      host
        .findAllNodeIds(q)
        .map((id) => host.snapshotNode(id)!)
        .filter(Boolean),
    model: () => decode<M>(finalEncoded) as M,
    scene: () => ({
      root: () => host.snapshotNode(ROOT_NODE_ID),
      nodeCount: () => host.liveNodeCount(),
      checksum: () => host.checksum(),
      dump: () => host.dumpTree(),
    }),
  } as unknown as TestApp<M>;

  return {
    app: dummyApp,
    frameChecksums: replayedChecksums,
    finalChecksum,
    finalModel,
    matchedAllFrames: matchedAll,
  };
}
