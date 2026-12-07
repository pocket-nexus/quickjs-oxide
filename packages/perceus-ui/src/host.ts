// Host-agnostic Retained Scene Interface & Dual Verification Hosts for Perceus-UI v4.
// Core 8 scene operations run universally across PocketJS MCUs, Desktop GPU hosts, Web DOM,
// and headless test/benchmark arenas; optional capability extensions support native animations
// (`ui.animate`), rich text inputs, layout measurement, portals, and clipboards.

export const NODE_VIEW: number = 0;
export const NODE_TEXT: number = 1;
export const NODE_IMAGE: number = 2;
export const NODE_ANCHOR: number = 3;

export const ROOT_NODE_ID: number = 1;

export const PROP_X: number = 0;
export const PROP_Y: number = 1;
export const PROP_W: number = 2;
export const PROP_H: number = 3;
export const PROP_OPACITY: number = 4;
export const PROP_SCALE_X: number = 5;
export const PROP_SCALE_Y: number = 6;
export const PROP_ROTATION: number = 7;
export const PROP_BG_COLOR: number = 8;
export const PROP_FG_COLOR: number = 9;
export const PROP_BORDER_RADIUS: number = 10;
export const PROP_VISIBLE: number = 11;
export const PROP_Z_INDEX: number = 12;
export const PROP_VALUE: number = 13;
export const PROP_SCALE: number = 14;
export const PROP_TRANSLATE_X: number = 15;
export const PROP_TRANSLATE_Y: number = 16;
export const PROP_ORIGIN_X: number = 17;
export const PROP_ORIGIN_Y: number = 18;
export const PROP_BORDER_COLOR: number = 19;
export const PROP_BORDER_WIDTH: number = 20;
export const PROP_FONT_SLOT: number = 21;
export const PROP_TEXT_ALIGN: number = 22;
export const PROP_OVERFLOW: number = 23;
export const PROP_CONTAIN: number = 24;
export const PROP_DISPLAY: number = 25;
export const PROP_HIT_PASS: number = 26;
export const PROP_RIGHT: number = 27;
export const PROP_BOTTOM: number = 28;
export const PROP_COUNT: number = 32;

// Exact PocketJS `ENUMS.Easing` ordinals (`contracts/spec/spec.ts`)
export const EASING_LINEAR: number = 0;
export const EASING_IN: number = 1;
export const EASING_OUT: number = 2;
export const EASING_IN_OUT: number = 3;
export const EASING_OUT_BACK: number = 4;
export const EASING_SPRING: number = 5;
export const EASING_SPRING_BOUNCY: number = 6;

export type EasingName =
  | "linear"
  | "in"
  | "out"
  | "in-out"
  | "out-back"
  | "spring"
  | "spring-bouncy";

export interface HostInputExtension {
  setTextValue: (nodeId: number, value: string) => void;
  setSelection: (nodeId: number, start: number, end: number) => void;
  focus: (nodeId: number) => void;
  blur: (nodeId: number) => void;
}

export interface HostLayoutExtension {
  measureNode: (nodeId: number, outRect: Float32Array) => boolean;
  getPortalRoot: (layer: string) => number;
}

export interface HostClipboardExtension {
  readText: () => Promise<string>;
  writeText: (text: string) => Promise<void>;
}

export interface RenderHost {
  createNode: (kind: number) => number;
  destroyNode: (nodeId: number) => void;
  insertBefore: (parentId: number, childId: number, anchorId: number) => void;
  removeNode: (parentId: number, childId: number) => void;
  setStyle: (nodeId: number, styleId: number) => void;
  setProp: (nodeId: number, propId: number, value: number) => void;
  setText: (nodeId: number, text: string) => void;
  setImage?: (nodeId: number, handle: number) => void;
  animate?: (
    nodeId: number,
    propId: number,
    to: number,
    durMs: number,
    easing: number,
    delayMs: number
  ) => number;
  cancelAnim?: (animId: number) => void;
  setActive?: (nodeId: number, active: number) => void;
  requestFrame?: () => void;
  commit: () => void;
  input?: HostInputExtension;
  layout?: HostLayoutExtension;
  clipboard?: HostClipboardExtension;
}

export interface HostStats {
  creates: number;
  destroys: number;
  inserts: number;
  removes: number;
  styleWrites: number;
  propWrites: number;
  textWrites: number;
  imageWrites: number;
  animations: number;
  canceledAnimations: number;
  commits: number;
}

export interface MockNode {
  id: number;
  kind: number;
  alive: boolean;
  parent: number;
  style: number;
  image: number;
  text: string;
  props: Float64Array;
  children: number[];
}

export interface TreeMockHost extends RenderHost {
  nodes: Map<number, MockNode>;
  stats: HostStats;
  log: string[];
  recordLog: boolean;
}

function makeMockNode(id: number, kind: number): MockNode {
  const props = new Float64Array(PROP_COUNT);
  return {
    id: id,
    kind: kind,
    alive: true,
    parent: 0,
    style: -1,
    image: -1,
    text: "",
    props: props,
    children: [],
  };
}

export function createTreeMockHost(recordLog: boolean): TreeMockHost {
  const nodes = new Map<number, MockNode>();
  nodes.set(ROOT_NODE_ID, makeMockNode(ROOT_NODE_ID, NODE_VIEW));
  let nextId: number = 2;
  let nextAnimId: number = 1;

  const stats: HostStats = {
    creates: 0,
    destroys: 0,
    inserts: 0,
    removes: 0,
    styleWrites: 0,
    propWrites: 0,
    textWrites: 0,
    imageWrites: 0,
    animations: 0,
    canceledAnimations: 0,
    commits: 0,
  };
  const log: string[] = [];

  const host: TreeMockHost = {
    nodes: nodes,
    stats: stats,
    log: log,
    recordLog: recordLog,

    createNode(kind: number): number {
      const id = nextId;
      nextId = nextId + 1;
      nodes.set(id, makeMockNode(id, kind));
      stats.creates = stats.creates + 1;
      if (host.recordLog) {
        log.push("create:" + id + ":" + kind);
      }
      return id;
    },

    destroyNode(nodeId: number): void {
      const node = nodes.get(nodeId);
      if (!node || !node.alive) {
        throw new Error("destroyNode on invalid node " + nodeId);
      }
      if (node.parent !== 0) {
        const p = nodes.get(node.parent);
        if (p) {
          const idx = p.children.indexOf(nodeId);
          if (idx >= 0) {
            p.children.splice(idx, 1);
          }
        }
        node.parent = 0;
      }
      const stack: number[] = [nodeId];
      while (stack.length > 0) {
        const curId = stack.pop() as number;
        const cur = nodes.get(curId);
        if (cur && cur.alive) {
          cur.alive = false;
          cur.parent = 0;
          for (let i = 0; i < cur.children.length; i = i + 1) {
            stack.push(cur.children[i]);
          }
          cur.children.length = 0;
        }
      }
      stats.destroys = stats.destroys + 1;
      if (host.recordLog) {
        log.push("destroy:" + nodeId);
      }
    },

    insertBefore(parentId: number, childId: number, anchorId: number): void {
      const parent = nodes.get(parentId);
      const child = nodes.get(childId);
      if (!parent || !parent.alive) {
        throw new Error("insertBefore invalid parent " + parentId);
      }
      if (!child || !child.alive) {
        throw new Error("insertBefore invalid child " + childId);
      }
      if (child.parent !== 0) {
        const oldParent = nodes.get(child.parent);
        if (oldParent) {
          const oldIdx = oldParent.children.indexOf(childId);
          if (oldIdx >= 0) {
            oldParent.children.splice(oldIdx, 1);
          }
        }
      }
      child.parent = parentId;
      if (anchorId === 0) {
        parent.children.push(childId);
      } else {
        const anchorIdx = parent.children.indexOf(anchorId);
        if (anchorIdx < 0) {
          throw new Error("insertBefore anchor " + anchorId + " not in parent " + parentId);
        }
        parent.children.splice(anchorIdx, 0, childId);
      }
      stats.inserts = stats.inserts + 1;
      if (host.recordLog) {
        log.push("insert:" + parentId + ":" + childId + ":" + anchorId);
      }
    },

    removeNode(parentId: number, childId: number): void {
      const parent = nodes.get(parentId);
      const child = nodes.get(childId);
      if (!parent || !child) {
        throw new Error("removeNode invalid ids " + parentId + "/" + childId);
      }
      const idx = parent.children.indexOf(childId);
      if (idx >= 0) {
        parent.children.splice(idx, 1);
      }
      child.parent = 0;
      stats.removes = stats.removes + 1;
      if (host.recordLog) {
        log.push("remove:" + parentId + ":" + childId);
      }
    },

    setStyle(nodeId: number, styleId: number): void {
      const node = nodes.get(nodeId);
      if (!node || !node.alive) {
        throw new Error("setStyle invalid node " + nodeId);
      }
      node.style = styleId;
      stats.styleWrites = stats.styleWrites + 1;
      if (host.recordLog) {
        log.push("style:" + nodeId + ":" + styleId);
      }
    },

    setProp(nodeId: number, propId: number, value: number): void {
      const node = nodes.get(nodeId);
      if (!node || !node.alive) {
        throw new Error("setProp invalid node " + nodeId);
      }
      node.props[propId] = value;
      stats.propWrites = stats.propWrites + 1;
      if (host.recordLog) {
        log.push("prop:" + nodeId + ":" + propId + ":" + value);
      }
    },

    setText(nodeId: number, text: string): void {
      const node = nodes.get(nodeId);
      if (!node || !node.alive) {
        throw new Error("setText invalid node " + nodeId);
      }
      node.text = text;
      stats.textWrites = stats.textWrites + 1;
      if (host.recordLog) {
        log.push("text:" + nodeId + ":" + text);
      }
    },

    setImage(nodeId: number, handle: number): void {
      const node = nodes.get(nodeId);
      if (!node || !node.alive) {
        throw new Error("setImage invalid node " + nodeId);
      }
      node.image = handle;
      stats.imageWrites = stats.imageWrites + 1;
      if (host.recordLog) {
        log.push("image:" + nodeId + ":" + handle);
      }
    },

    animate(
      nodeId: number,
      propId: number,
      to: number,
      durMs: number,
      easing: number,
      delayMs: number
    ): number {
      const node = nodes.get(nodeId);
      if (!node || !node.alive) {
        throw new Error("animate invalid node " + nodeId);
      }
      if (propId >= 0 && propId < PROP_COUNT) {
        node.props[propId] = to;
      }
      const animId = nextAnimId;
      nextAnimId = nextAnimId + 1;
      stats.animations = stats.animations + 1;
      if (host.recordLog) {
        log.push("anim:" + nodeId + ":" + propId + ":" + to + ":" + durMs + ":" + easing + ":" + delayMs);
      }
      return animId;
    },

    cancelAnim(animId: number): void {
      stats.canceledAnimations = stats.canceledAnimations + 1;
      if (host.recordLog) {
        log.push("cancelAnim:" + animId);
      }
    },

    commit(): void {
      stats.commits = stats.commits + 1;
      if (host.recordLog) {
        log.push("commit");
      }
    },
  };

  return host;
}

function hashStr(h: number, s: string): number {
  let acc = h | 0;
  for (let i = 0; i < s.length; i = i + 1) {
    acc = Math.imul(acc ^ s.charCodeAt(i), 16777619) | 0;
  }
  return acc;
}

// Computes an order-sensitive deterministic FNV-1a digest of all visible (non-anchor)
// nodes reachable from ROOT_NODE_ID so two UI frameworks rendering the same logical
// scene produce the exact same 32-bit checksum.
export function checksumScene(host: TreeMockHost): number {
  let h: number = -2128831035;
  const stack: number[] = [ROOT_NODE_ID];
  while (stack.length > 0) {
    const id = stack.pop() as number;
    const node = host.nodes.get(id);
    if (!node || !node.alive) {
      continue;
    }
    if (node.kind !== NODE_ANCHOR) {
      h = Math.imul(h ^ (node.kind + 17), 16777619) | 0;
      h = Math.imul(h ^ (node.style + 31), 16777619) | 0;
      for (let p = 0; p < PROP_COUNT; p = p + 1) {
        const pv = (node.props[p] * 100) | 0;
        h = Math.imul(h ^ (pv + p), 16777619) | 0;
      }
      if (node.kind === NODE_TEXT) {
        const th = hashStr(-2128831035, node.text);
        h = Math.imul(h ^ th, 16777619) | 0;
      }
    }
    for (let i = node.children.length - 1; i >= 0; i = i - 1) {
      stack.push(node.children[i]);
    }
  }
  return h >>> 0;
}

// Zero-allocation typed-array retained command host for pure engine/framework benchmarking
// (models a C/Rust native scene arena so MockHost JS Map/Array allocations never skew heap metrics).
export interface FastBufferHost extends RenderHost {
  maxNodes: number;
  kindBuf: Int32Array;
  aliveBuf: Uint8Array;
  parentBuf: Int32Array;
  firstChild: Int32Array;
  lastChild: Int32Array;
  prevSib: Int32Array;
  nextSib: Int32Array;
  styleBuf: Int32Array;
  textHashBuf: Int32Array;
  propBuf: Float64Array;
  opCount: number;
  commitCount: number;
}

export function createFastBufferHost(maxNodes: number): FastBufferHost {
  const kindBuf = new Int32Array(maxNodes);
  const aliveBuf = new Uint8Array(maxNodes);
  const parentBuf = new Int32Array(maxNodes);
  const firstChild = new Int32Array(maxNodes);
  const lastChild = new Int32Array(maxNodes);
  const prevSib = new Int32Array(maxNodes);
  const nextSib = new Int32Array(maxNodes);
  const styleBuf = new Int32Array(maxNodes);
  const textHashBuf = new Int32Array(maxNodes);
  const propBuf = new Float64Array(maxNodes * PROP_COUNT);
  const freeIds = new Int32Array(maxNodes);
  let freeTop: number = 0;
  let highWater: number = 2;

  styleBuf.fill(-1);
  aliveBuf[ROOT_NODE_ID] = 1;
  kindBuf[ROOT_NODE_ID] = NODE_VIEW;

  function unlinkChild(parentId: number, childId: number): void {
    if (parentBuf[childId] !== parentId) {
      return;
    }
    const p = prevSib[childId];
    const n = nextSib[childId];
    if (p !== 0) {
      nextSib[p] = n;
    } else {
      firstChild[parentId] = n;
    }
    if (n !== 0) {
      prevSib[n] = p;
    } else {
      lastChild[parentId] = p;
    }
    prevSib[childId] = 0;
    nextSib[childId] = 0;
    parentBuf[childId] = 0;
  }

  const host: FastBufferHost = {
    maxNodes: maxNodes,
    kindBuf: kindBuf,
    aliveBuf: aliveBuf,
    parentBuf: parentBuf,
    firstChild: firstChild,
    lastChild: lastChild,
    prevSib: prevSib,
    nextSib: nextSib,
    styleBuf: styleBuf,
    textHashBuf: textHashBuf,
    propBuf: propBuf,
    opCount: 0,
    commitCount: 0,

    createNode(kind: number): number {
      let id: number = 0;
      if (freeTop > 0) {
        freeTop = freeTop - 1;
        id = freeIds[freeTop];
      } else {
        id = highWater;
        highWater = highWater + 1;
      }
      kindBuf[id] = kind;
      aliveBuf[id] = 1;
      parentBuf[id] = 0;
      firstChild[id] = 0;
      lastChild[id] = 0;
      prevSib[id] = 0;
      nextSib[id] = 0;
      styleBuf[id] = -1;
      textHashBuf[id] = 0;
      const base = id * PROP_COUNT;
      for (let i = 0; i < PROP_COUNT; i = i + 1) {
        propBuf[base + i] = 0;
      }
      host.opCount = (host.opCount + 1) | 0;
      return id;
    },

    destroyNode(nodeId: number): void {
      const p = parentBuf[nodeId];
      if (p !== 0) {
        unlinkChild(p, nodeId);
      }
      let cur: number = nodeId;
      while (cur !== 0) {
        const fc = firstChild[cur];
        if (fc !== 0) {
          firstChild[cur] = nextSib[fc];
          parentBuf[fc] = cur;
          cur = fc;
        } else {
          const back = parentBuf[cur];
          aliveBuf[cur] = 0;
          parentBuf[cur] = 0;
          lastChild[cur] = 0;
          prevSib[cur] = 0;
          nextSib[cur] = 0;
          freeIds[freeTop] = cur;
          freeTop = freeTop + 1;
          if (cur === nodeId) {
            break;
          }
          cur = back;
        }
      }
      host.opCount = (host.opCount + 1) | 0;
    },

    insertBefore(parentId: number, childId: number, anchorId: number): void {
      const oldP = parentBuf[childId];
      if (oldP !== 0) {
        unlinkChild(oldP, childId);
      }
      parentBuf[childId] = parentId;
      if (anchorId === 0) {
        const last = lastChild[parentId];
        prevSib[childId] = last;
        nextSib[childId] = 0;
        if (last !== 0) {
          nextSib[last] = childId;
        } else {
          firstChild[parentId] = childId;
        }
        lastChild[parentId] = childId;
      } else {
        const prev = prevSib[anchorId];
        prevSib[childId] = prev;
        nextSib[childId] = anchorId;
        prevSib[anchorId] = childId;
        if (prev !== 0) {
          nextSib[prev] = childId;
        } else {
          firstChild[parentId] = childId;
        }
      }
      host.opCount = (host.opCount + 1) | 0;
    },

    removeNode(parentId: number, childId: number): void {
      unlinkChild(parentId, childId);
      host.opCount = (host.opCount + 1) | 0;
    },

    setStyle(nodeId: number, styleId: number): void {
      styleBuf[nodeId] = styleId;
      host.opCount = (host.opCount + 1) | 0;
    },

    setProp(nodeId: number, propId: number, value: number): void {
      propBuf[nodeId * PROP_COUNT + propId] = value;
      host.opCount = (host.opCount + 1) | 0;
    },

    setText(nodeId: number, text: string): void {
      textHashBuf[nodeId] = hashStr(-2128831035, text);
      host.opCount = (host.opCount + 1) | 0;
    },

    commit(): void {
      host.commitCount = (host.commitCount + 1) | 0;
    },
  };

  return host;
}

export function checksumFastHost(host: FastBufferHost): number {
  let h: number = -2128831035;
  let cur: number = ROOT_NODE_ID;
  while (cur !== 0) {
    if (host.kindBuf[cur] !== NODE_ANCHOR) {
      h = Math.imul(h ^ (host.kindBuf[cur] + 17), 16777619) | 0;
      h = Math.imul(h ^ (host.styleBuf[cur] + 31), 16777619) | 0;
      const base = cur * PROP_COUNT;
      for (let p = 0; p < PROP_COUNT; p = p + 1) {
        const pv = (host.propBuf[base + p] * 100) | 0;
        h = Math.imul(h ^ (pv + p), 16777619) | 0;
      }
      if (host.kindBuf[cur] === NODE_TEXT) {
        h = Math.imul(h ^ host.textHashBuf[cur], 16777619) | 0;
      }
    }
    const fc = host.firstChild[cur];
    if (fc !== 0) {
      cur = fc;
    } else {
      while (cur !== 0 && host.nextSib[cur] === 0) {
        if (cur === ROOT_NODE_ID) {
          cur = 0;
          break;
        }
        cur = host.parentBuf[cur];
      }
      if (cur !== 0) {
        cur = host.nextSib[cur];
      }
    }
  }
  return h >>> 0;
}
