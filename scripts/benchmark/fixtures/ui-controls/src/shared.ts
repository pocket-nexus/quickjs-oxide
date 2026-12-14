/**
 * Shared flat-buffer host mirror & deterministic workload specifications for
 * the 6 fixed-version UI framework control bundles (`solid`, `vue-vapor`,
 * `octane`, `preact`, `react`, `svelte`).
 *
 * Every control connects to `globalThis.ui` (`FlatBufferUiHost` in Rust when
 * running on `qjs --ui-flat-host` / `OXIDE_UI_FLAT_HOST=1`, or the bit-exact
 * BigInt FNV-1a JS mirror when running standalone) and resolves Tailwind class
 * strings through `globalThis.__uiStyleMap` (produced by `qjsc ui build`).
 */

export interface RawUiHost {
  createNode(kind: number): number;
  destroyNode(id: number): void;
  insertBefore(parent: number, child: number, anchor?: number): void;
  removeChild(parent: number, child: number): void;
  setStyle(id: number, styleId: number): void;
  setProp(id: number, propId: number, val: number): void;
  setText(id: number, text: string): void;
  replaceText?(id: number, text: string): void;
  checksumHex(): string;
  ops(): number;
  reset(): void;
}

declare global {
  // eslint-disable-next-line no-var
  var __uiStyleMap: Record<string, number> | undefined;
  // eslint-disable-next-line no-var
  var __runControlWorkload: ((workload: string, iterations: number) => void) | undefined;
}

export function getUi(): RawUiHost {
  const host = (globalThis as unknown as { ui?: RawUiHost }).ui;
  if (!host) {
    throw new Error("globalThis.ui host is not installed");
  }
  return host;
}

export function canonicalizeClasses(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  const parts = trimmed.split(/\s+/);
  if (parts.length <= 1) return parts[0]!;
  parts.sort();
  let out = parts[0]!;
  for (let i = 1; i < parts.length; i++) {
    if (parts[i] !== parts[i - 1]) out += " " + parts[i]!;
  }
  return out;
}

const styleLookupCache = new Map<string, number>();

export function resetStyleLookupCache(): void {
  styleLookupCache.clear();
}

export function resolveStyleId(className: string | undefined | null): number {
  if (!className) return -1;
  const cached = styleLookupCache.get(className);
  if (cached !== undefined) return cached;
  const map = globalThis.__uiStyleMap;
  if (!map) return -1;
  let id = map[className];
  if (id === undefined) {
    const canon = canonicalizeClasses(className);
    id = canon ? map[canon] : -1;
  }
  const resolved = id === undefined ? -1 : id;
  styleLookupCache.set(className, resolved);
  return resolved;
}

export function cx(...parts: Array<string | false | null | undefined>): string {
  let out = "";
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    if (p) out = out ? out + " " + p : p;
  }
  return out;
}

// ---------------------------------------------------------------------------
// Unified Non-DOM NodeMirror over `globalThis.ui`
//   - `<view>` -> `ui.createNode(0)` (`NODE_VIEW`)
//   - `<text>` -> `ui.createNode(1)` (`NODE_TEXT`)
//   - `#text` leaf inside `<text>` -> writes `ui.setText(parent.id, text)`
//     directly on the `<text>` element (0 extra native child nodes!)
//   - `#comment` anchor -> virtual marker (`id = 0`), resolving `nextNativeId`
//     for `ui.insertBefore(parent.id, child.id, anchorId)`!
// ---------------------------------------------------------------------------

export class MirrorNode {
  id: number;
  kind: "root" | "view" | "text" | "#text" | "#comment";
  parent: MirrorNode | null = null;
  firstChild: MirrorNode | null = null;
  lastChild: MirrorNode | null = null;
  prevSibling: MirrorNode | null = null;
  nextSibling: MirrorNode | null = null;
  private _className = "";
  styleId = -1;
  private _text = "";

  // DOM-shim compatibility fields (`nodeType`: 1 elem, 3 text, 8 comment)
  nodeType: number;
  tagName: string;

  constructor(id: number, kind: MirrorNode["kind"]) {
    this.id = id;
    this.kind = kind;
    this.nodeType = kind === "#text" ? 3 : kind === "#comment" ? 8 : 1;
    this.tagName = kind.toUpperCase();
  }

  get className(): string {
    return this._className;
  }

  set className(val: string) {
    setMirrorClass(this, val);
  }

  _getClassRaw(): string {
    return this._className;
  }

  _setClassRaw(s: string): void {
    this._className = s;
  }

  get data(): string {
    return this._text;
  }

  set data(val: string) {
    replaceMirrorText(this, val);
  }

  get nodeValue(): string {
    return this._text;
  }

  set nodeValue(val: string) {
    replaceMirrorText(this, val);
  }

  get textContent(): string {
    return this._text;
  }

  set textContent(val: string) {
    const s = val == null ? "" : String(val);
    if (this.kind === "text") {
      if (this._text !== s) {
        this._text = s;
        const ui = getUi();
        if (ui.replaceText) ui.replaceText(this.id, s);
        else ui.setText(this.id, s);
      }
    } else if (this.kind === "#text") {
      replaceMirrorText(this, s);
    }
  }

  _getText(): string {
    return this._text;
  }

  _setTextRaw(s: string): void {
    this._text = s;
  }

  get childNodes(): MirrorNode[] {
    const out: MirrorNode[] = [];
    let cur = this.firstChild;
    while (cur) {
      out.push(cur);
      cur = cur.nextSibling;
    }
    return out;
  }

  get parentNode(): MirrorNode | null {
    return this.parent;
  }

  get ownerDocument(): unknown {
    return (globalThis as Record<string, unknown>).document;
  }

  get namespaceURI(): string {
    return "http://www.w3.org/1999/xhtml";
  }

  get previousSibling(): MirrorNode | null {
    return this.prevSibling;
  }

  replaceChild(newChild: MirrorNode, oldChild: MirrorNode): MirrorNode {
    insertMirrorNode(this, newChild, oldChild);
    removeMirrorNode(this, oldChild);
    return oldChild;
  }

  setAttribute(name: string, value: unknown): void {
    if (name === "class" || name === "className") {
      setMirrorClass(this, value == null ? "" : String(value));
    }
  }

  removeAttribute(name: string): void {
    if (name === "class" || name === "className") {
      setMirrorClass(this, "");
    }
  }

  appendChild(child: MirrorNode): MirrorNode {
    insertMirrorNode(this, child, null);
    return child;
  }

  insertBefore(child: MirrorNode, anchor: MirrorNode | null): MirrorNode {
    insertMirrorNode(this, child, anchor ?? null);
    return child;
  }

  removeChild(child: MirrorNode): MirrorNode {
    removeMirrorNode(this, child);
    return child;
  }

  remove(): void {
    if (this.parent) {
      removeMirrorNode(this.parent, this);
    }
  }

  cloneNode(deep = false): MirrorNode {
    if (this.kind === "#text") return createMirrorText(this._text);
    if (this.kind === "#comment") return createMirrorComment(this._text);
    const copy = createMirrorElement(this.kind === "text" ? "text" : "view");
    if (this._className) setMirrorClass(copy, this._className);
    if (this.kind === "text" && this._text) {
      copy.textContent = this._text;
    }
    if (deep) {
      let c = this.firstChild;
      while (c) {
        copy.appendChild(c.cloneNode(true));
        c = c.nextSibling;
      }
    }
    return copy;
  }

  addEventListener(): void {}
  removeEventListener(): void {}
}

export const rootMirror = new MirrorNode(1, "root");

export function resetMirrorTree(): void {
  rootMirror.firstChild = null;
  rootMirror.lastChild = null;
  resetStyleLookupCache();
}

export function createMirrorElement(tag: string): MirrorNode {
  const lower = tag.toLowerCase();
  const isText = lower === "text" || lower === "span";
  const id = getUi().createNode(isText ? 1 : 0);
  return new MirrorNode(id, isText ? "text" : "view");
}

export function createMirrorText(value: unknown): MirrorNode {
  const n = new MirrorNode(0, "#text");
  n._setTextRaw(value == null ? "" : String(value));
  return n;
}

export function createMirrorComment(data = ""): MirrorNode {
  const n = new MirrorNode(0, "#comment");
  n._setTextRaw(data);
  return n;
}

export function setMirrorClass(node: MirrorNode, cls: string | undefined | null): void {
  if (node.id <= 0) return;
  const next = cls ?? "";
  if (node._getClassRaw() === next && node.styleId !== -1) return;
  node._setClassRaw(next);
  const sid = resolveStyleId(next);
  if (node.styleId !== sid) {
    node.styleId = sid;
    getUi().setStyle(node.id, sid);
  }
}

export function replaceMirrorText(node: MirrorNode, value: unknown): void {
  const s = value == null ? "" : String(value);
  if (node.kind === "#text") {
    if (node._getText() === s) return;
    node._setTextRaw(s);
    const p = node.parent;
    if (p && p.kind === "text") {
      syncTextParentFromLeaves(p);
    }
  } else if (node.kind === "text") {
    node.textContent = s;
  }
}

function syncTextParentFromLeaves(parent: MirrorNode): void {
  let combined = "";
  let c = parent.firstChild;
  while (c) {
    if (c.kind === "#text") combined += c._getText();
    c = c.nextSibling;
  }
  if (parent._getText() !== combined) {
    parent._setTextRaw(combined);
    const ui = getUi();
    if (ui.replaceText) ui.replaceText(parent.id, combined);
    else ui.setText(parent.id, combined);
  }
}

function unlinkMirrorOnly(node: MirrorNode): void {
  const p = node.parent;
  if (!p) return;
  if (node.prevSibling) node.prevSibling.nextSibling = node.nextSibling;
  else p.firstChild = node.nextSibling;
  if (node.nextSibling) node.nextSibling.prevSibling = node.prevSibling;
  else p.lastChild = node.prevSibling;
  node.parent = null;
  node.prevSibling = null;
  node.nextSibling = null;
}

function findNextNativeId(start: MirrorNode | null): number {
  let cur = start;
  while (cur) {
    if (cur.id > 0) return cur.id;
    cur = cur.nextSibling;
  }
  return 0;
}

export function insertMirrorNode(
  parent: MirrorNode,
  node: MirrorNode,
  anchor: MirrorNode | null = null,
): void {
  if (anchor === node) return;
  const oldParent = node.parent;
  unlinkMirrorOnly(node);
  node.parent = parent;
  if (!anchor) {
    const tail = parent.lastChild;
    node.prevSibling = tail;
    node.nextSibling = null;
    if (tail) tail.nextSibling = node;
    else parent.firstChild = node;
    parent.lastChild = node;
  } else {
    const prev = anchor.prevSibling;
    node.prevSibling = prev;
    node.nextSibling = anchor;
    anchor.prevSibling = node;
    if (prev) prev.nextSibling = node;
    else parent.firstChild = node;
  }

  if (node.kind === "#text") {
    if (oldParent && oldParent !== parent && oldParent.kind === "text") {
      syncTextParentFromLeaves(oldParent);
    }
    if (parent.kind === "text") {
      syncTextParentFromLeaves(parent);
    }
    return;
  }
  if (node.id > 0 && parent.id > 0) {
    const nativeAnchor = findNextNativeId(node.nextSibling);
    getUi().insertBefore(parent.id, node.id, nativeAnchor);
  }
}

export function removeMirrorNode(parent: MirrorNode, node: MirrorNode): void {
  if (node.parent !== parent) return;
  unlinkMirrorOnly(node);
  if (node.kind === "#text") {
    if (parent.kind === "text") {
      syncTextParentFromLeaves(parent);
    }
    return;
  }
  if (node.id > 0) {
    getUi().destroyNode(node.id);
  }
}

export function installMinimalDomShim(): {
  document: Record<string, unknown>;
  root: MirrorNode;
} {
  interface BlueprintNode {
    tag: string; // "svg" | "math" | "view" | "text" | "#text" | "#comment"
    cls: string;
    txt: string;
    children: BlueprintNode[];
    readonly firstChild: BlueprintNode | null;
    readonly childNodes: BlueprintNode[];
    cloneNode(deep?: boolean): MirrorNode;
  }

  const makeBlueprint = (tag: string, cls = "", txt = ""): BlueprintNode => {
    const children: BlueprintNode[] = [];
    const bp: BlueprintNode = {
      tag,
      cls,
      txt,
      children,
      get firstChild() {
        return children[0] ?? null;
      },
      get childNodes() {
        return children;
      },
      cloneNode(deep = true): MirrorNode {
        if (tag === "#text") return createMirrorText(txt);
        if (tag === "#comment") return createMirrorComment(txt);
        if (tag === "svg" || tag === "math") {
          const wrap = new MirrorNode(0, "root");
          if (deep) {
            for (const c of children) wrap.appendChild(c.cloneNode(true));
          }
          return wrap;
        }
        const el = createMirrorElement(tag);
        if (cls) setMirrorClass(el, cls);
        if (deep) {
          for (const c of children) el.appendChild(c.cloneNode(true));
        }
        return el;
      },
    };
    return bp;
  };

  const templateHtmlToBlueprint = (html: string): BlueprintNode | null => {
    const tokens = html.match(/<\/?[a-zA-Z0-9_-]+[^>]*>|<!--[\s\S]*?-->|[^<]+/g) ?? [];
    const stack: BlueprintNode[] = [];
    let topRoot: BlueprintNode | null = null;
    for (const raw of tokens) {
      if (raw.startsWith("</")) {
        const closeTag = raw.slice(2, -1).trim().toLowerCase();
        for (let k = stack.length - 1; k >= 0; k--) {
          if (stack[k]!.tag === closeTag) {
            stack.length = k;
            break;
          }
        }
      } else if (raw.startsWith("<!--")) {
        const c = makeBlueprint("#comment", "", raw.slice(4, -3));
        if (stack.length > 0) stack[stack.length - 1]!.children.push(c);
        else topRoot = c;
      } else if (raw.startsWith("<")) {
        const selfClose = raw.endsWith("/>");
        const tagMatch = /^<([a-zA-Z0-9_-]+)/.exec(raw);
        const tag = (tagMatch ? tagMatch[1]! : "view").toLowerCase();
        const clsMatch = /\bclass="([^"]*)"/.exec(raw);
        const bp = makeBlueprint(tag, clsMatch?.[1] ?? "", "");
        if (stack.length > 0) stack[stack.length - 1]!.children.push(bp);
        else topRoot = bp;
        if (!selfClose) stack.push(bp);
      } else if (raw.length > 0) {
        const tn = makeBlueprint("#text", "", raw);
        if (stack.length > 0) stack[stack.length - 1]!.children.push(tn);
        else topRoot = tn;
      }
    }
    return topRoot;
  };

  const doc: Record<string, unknown> = {
    nodeType: 9,
    body: rootMirror,
    documentElement: rootMirror,
    createElement(tag: string) {
      if (tag.toLowerCase() === "template") {
        let parsed: BlueprintNode | null = null;
        return {
          set innerHTML(html: string) {
            parsed = templateHtmlToBlueprint(html);
          },
          get innerHTML() {
            return "";
          },
          get content() {
            return {
              get childNodes() {
                return parsed ? [parsed] : [];
              },
              get firstChild() {
                return parsed;
              },
              cloneNode(deep = true) {
                const cloned = parsed ? parsed.cloneNode(deep) : null;
                return {
                  childNodes: cloned ? [cloned] : [],
                  firstChild: cloned,
                };
              },
            };
          },
        };
      }
      return createMirrorElement(tag);
    },
    createElementNS(_ns: string, tag: string) {
      return createMirrorElement(tag);
    },
    createTextNode(text = "") {
      return createMirrorText(text);
    },
    createComment(data = "") {
      return createMirrorComment(data);
    },
    createDocumentFragment() {
      return new MirrorNode(0, "root");
    },
    querySelector() {
      return null;
    },
    addEventListener() {},
    removeEventListener() {},
  };

  const g = globalThis as Record<string, any>;
  const bindInstanceOf = (name: string, pred: (v: unknown) => boolean) => {
    const Cls = class {
      static [Symbol.hasInstance](v: unknown): boolean {
        return pred(v);
      }
    };
    g[name] = Cls;
  };
  bindInstanceOf("Node", (v) => v instanceof MirrorNode);
  bindInstanceOf("Element", (v) => v instanceof MirrorNode && v.nodeType === 1);
  bindInstanceOf("HTMLElement", (v) => v instanceof MirrorNode && v.nodeType === 1);
  bindInstanceOf("Text", (v) => v instanceof MirrorNode && v.nodeType === 3);
  bindInstanceOf("Comment", (v) => v instanceof MirrorNode && v.nodeType === 8);
  if (!g.window) g.window = globalThis;
  g.document = doc;
  g.__pocketDocument = doc;
  return { document: doc, root: rootMirror };
}

// ---------------------------------------------------------------------------
// Deterministic Shared Data & Transitions (matches Perceus-UI `.tsx` 1:1!)
// ---------------------------------------------------------------------------

export interface HeroCardData {
  id: number;
  name: string;
  loadPct: number;
  online: boolean;
}

export interface HeroState {
  ticks: number;
  highContrast: boolean;
  powerMode: number;
  fps: number;
  heapKb: number;
  cards: HeroCardData[];
}

export function initialHeroState(): HeroState {
  return {
    ticks: 0,
    highContrast: false,
    powerMode: 1,
    fps: 60,
    heapKb: 144,
    cards: [
      { id: 1, name: "Compositor", loadPct: 28, online: true },
      { id: 2, name: "Planner", loadPct: 14, online: true },
      { id: 3, name: "Telemetry", loadPct: 36, online: true },
      { id: 4, name: "AudioDSP", loadPct: 22, online: false },
      { id: 5, name: "TouchBus", loadPct: 19, online: true },
      { id: 6, name: "PowerPMIC", loadPct: 11, online: true },
    ],
  };
}

export function nextHeroTransition(prev: HeroState): {
  ticks: number;
  highContrast: boolean;
  powerMode: number;
  fps: number;
  heapKb: number;
  cardIdx: number;
  nextLoadPct: number;
  nextOnline: boolean;
} {
  const f = prev.ticks + 1;
  const highContrast = (f & 7) === 0 ? !prev.highContrast : prev.highContrast;
  const powerMode = (f >> 2) % 3;
  const fps = powerMode === 0 ? 30 : 60;
  const heapKb = 144 + ((f * 3) % 16);
  const cardIdx = f % 6;
  const c = prev.cards[cardIdx]!;
  const nextOnline = (f & 3) === 0 ? !c.online : c.online;
  const nextLoadPct = nextOnline ? 10 + ((c.loadPct + 7 + (f & 3)) % 85) : 0;
  return { ticks: f, highContrast, powerMode, fps, heapKb, cardIdx, nextLoadPct, nextOnline };
}

export interface StatsChannelData {
  id: number;
  sample: number;
  hot: boolean;
}

export interface StatsState {
  ticks: number;
  alerts: number;
  peak: number;
  channels: StatsChannelData[];
}

export function initialStatsState(): StatsState {
  const channels: StatsChannelData[] = [];
  for (let i = 0; i < 16; i++) {
    channels.push({ id: i + 1, sample: 250 + i * 20, hot: false });
  }
  return { ticks: 0, alerts: 0, peak: 550, channels };
}

export function nextStatsTransition(prev: StatsState): {
  ticks: number;
  channelIdx: number;
  nextSample: number;
  nextHot: boolean;
  nextAlerts: number;
  nextPeak: number;
} {
  const f = prev.ticks + 1;
  const channelIdx = (f * 5) % 16;
  const ch = prev.channels[channelIdx]!;
  const nextSample = 200 + ((ch.sample + 29 + f) % 700);
  const nextHot = nextSample >= 750;
  let nextAlerts = prev.alerts;
  if (!ch.hot && nextHot) nextAlerts += 1;
  else if (ch.hot && !nextHot) nextAlerts -= 1;
  const nextPeak = nextSample > prev.peak ? nextSample : prev.peak;
  return { ticks: f, channelIdx, nextSample, nextHot, nextAlerts, nextPeak };
}

export interface MusicTrackData {
  id: number;
  title: string;
  liked: boolean;
}

export interface MusicState {
  ticks: number;
  playing: boolean;
  elapsedSec: number;
  activeTrackId: number;
  volume: number;
  tracks: MusicTrackData[];
}

export function initialMusicState(): MusicState {
  const tracks: MusicTrackData[] = [];
  for (let i = 0; i < 10; i++) {
    tracks.push({ id: i + 1, title: `Track-${i + 1}`, liked: (i & 1) === 0 });
  }
  return { ticks: 0, playing: true, elapsedSec: 0, activeTrackId: 1, volume: 65, tracks };
}

export function nextMusicTransition(prev: MusicState): {
  ticks: number;
  playing: boolean;
  elapsedSec: number;
  activeTrackId: number;
  volume: number;
  toggledTrackIdx: number;
} {
  const f = prev.ticks + 1;
  const elapsedSec = prev.elapsedSec + 1;
  const playing = f % 15 === 0 ? !prev.playing : prev.playing;
  const activeTrackId = f % 9 === 0 ? (prev.activeTrackId % 10) + 1 : prev.activeTrackId;
  const volume = 40 + ((f * 3) % 50);
  const toggledTrackIdx = f % 5 === 0 ? (f * 3) % 10 : -1;
  return { ticks: f, playing, elapsedSec, activeTrackId, volume, toggledTrackIdx };
}

export interface OpRowData {
  id: number;
  score: number;
}

export function makeRowsRange(startId: number, count: number): OpRowData[] {
  const out: OpRowData[] = new Array(count);
  for (let i = 0; i < count; i++) {
    const id = startId + i;
    out[i] = { id, score: (id * 13) % 1000 };
  }
  return out;
}

export function printBenchChecksum(): void {
  const ui = getUi();
  const out =
    typeof (globalThis as { print?: (s: string) => void }).print === "function"
      ? (globalThis as unknown as { print: (s: string) => void }).print
      : (s: string) => console.log(s);
  out(`checksum=${ui.checksumHex()} ops=${ui.ops()}`);
}
