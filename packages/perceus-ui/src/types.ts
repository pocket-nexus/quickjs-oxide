/**
 * Core TypeScript surface types for Perceus-UI v1.
 *
 * Matches docs/perceus-ui/programming-model.md (Sections 1-16) and
 * docs/perceus-ui/protocol.md (Linear Application Protocol v1).
 */

declare const __puiDraftTarget: unique symbol;
declare const __puiElemTarget: unique symbol;
declare const __puiFxBrand: unique symbol;
declare const __puiIndexViewBrand: unique symbol;
declare const __puiSharedBrand: unique symbol;
declare const __puiSharedTarget: unique symbol;

// ---------------------------------------------------------------------------
// Shared<T> & Json: Shared islands of deeply read-only ordinary data (`D18`)
// ---------------------------------------------------------------------------

/** Plain JSON-compatible acyclic data (`programming-model.md` Section 3.6). */
export type Json =
  | null
  | number
  | boolean
  | string
  | readonly Json[]
  | { readonly [key: string]: Json };

type SharedBuiltInLeaf =
  | number
  | boolean
  | string
  | null
  | undefined
  | symbol
  | bigint
  | ((...args: any[]) => any)
  | Date
  | RegExp
  | TypedArrayInstance
  | ArrayBuffer;

type DeepReadonlyPlain<T> = T extends SharedBuiltInLeaf
  ? T
  : T extends Map<infer K, infer V>
    ? ReadonlyMap<DeepReadonlyPlain<K>, DeepReadonlyPlain<V>>
    : T extends ReadonlyMap<infer K, infer V>
      ? ReadonlyMap<DeepReadonlyPlain<K>, DeepReadonlyPlain<V>>
      : T extends Set<infer V>
        ? ReadonlySet<DeepReadonlyPlain<V>>
        : T extends ReadonlySet<infer V>
          ? ReadonlySet<DeepReadonlyPlain<V>>
          : T extends readonly (infer U)[]
            ? readonly DeepReadonlyPlain<U>[]
            : T extends object
              ? { readonly [K in keyof T]: DeepReadonlyPlain<T[K]> }
              : T;

type DraftSharedView<T> = T extends SharedBuiltInLeaf
  ? T
  : T extends ReadonlyMap<any, any> | ReadonlySet<any>
    ? T
    : T extends readonly (infer U)[]
      ? readonly DraftSharedView<U>[]
      : T extends object
        ? { -readonly [K in keyof T]: DraftSharedView<T[K]> }
        : T;

/**
 * A shared island in `Model` (`D18`, `programming-model.md` Section 3.6):
 * ordinary immutable data managed by the collector, outside `PackedStruct` layout
 * and in-place update. Any code (ordinary TypeScript modules and external packages)
 * may read it, call standard methods on it, and retain references to it.
 */
export type Shared<T> = T extends number | boolean | string | null | undefined
  ? T
  : DeepReadonlyPlain<T> & {
      readonly [__puiSharedBrand]: true;
      readonly [__puiSharedTarget]?: T;
    };

// ---------------------------------------------------------------------------
// Focus<T>: Deeply read-only borrowed view of the model or a slice (I2)
// ---------------------------------------------------------------------------

/**
 * Read-only borrowed view of a linear model array (`D19`).
 * Standard JavaScript array methods (`.map`, `.filter`, `.some`, `.find`, `.reduce`, `.slice`)
 * are NEVER reinterpreted (`PUI310` on the linear tree); use `<For>` or the explicit
 * borrow-only array functions (`some`, `every`, `includes`, `indexOf`, `find`, `findIndex`,
 * `reduce`, `count`, `sum`, `min`, `max`, `select`) imported from `"perceus-ui"`.
 */
export interface FocusArray<T> {
  readonly [__puiElemTarget]?: T;
  readonly length: number;
  readonly [index: number]: Focus<T>;
  [Symbol.iterator](): IterableIterator<Focus<T>>;
}

/**
 * Read-only borrowed view of a model or model slice.
 * Preserves `Shared<T>` islands as ordinary readonly values with full standard JS methods,
 * while distributing across unions so discriminated unions narrow natively.
 */
export type Focus<T> = T extends
  | number
  | boolean
  | string
  | null
  | undefined
  | ((...args: any[]) => any)
  ? T
  : T extends { readonly [__puiSharedBrand]: true }
    ? T
    : T extends readonly (infer U)[]
      ? FocusArray<U>
      : T extends object
        ? { readonly [K in keyof T]: Focus<T[K]> }
        : T;

// ---------------------------------------------------------------------------
// Draft<T>: Linear mutable draft inside transactions (Section 4)
// ---------------------------------------------------------------------------

/**
 * Linear mutable draft view of a model array inside a `tx(...)` body (Section 4.3).
 * Exposes in-place linear array operations while hiding materializing methods.
 */
export interface DraftArray<T> {
  readonly [__puiDraftTarget]?: T[];
  readonly [__puiElemTarget]?: T;
  readonly length: number;
  [index: number]: Draft<T>;
  [Symbol.iterator](): IterableIterator<Draft<T>>;

  /** Append an element at the end; O(1) amortized. */
  push(value: T | Draft<T>): number;
  /** Remove and return the last element; O(1) amortized. */
  pop(): T | undefined;
  /** Insert an element at `index`; O(n). */
  insert(index: number, value: T | Draft<T>): void;
  /** Remove and return the element at `index` (transfers ownership); O(n). */
  removeAt(index: number): T;
  /** Remove every element satisfying `predicate`; returns count removed; O(n). */
  removeWhere(predicate: (item: Draft<T>, index: number) => boolean): number;
  /** Exchange elements at `i` and `j`; O(1). */
  swap(i: number, j: number): void;
  /** Relocate element from `from` index to `to` index; O(n). */
  move(from: number, to: number): void;
  /** Remove all elements; O(n). */
  clear(): void;
  /** Cut array length down to at most `len`; O(n). */
  truncate(len: number): void;
  /** Stable in-place sort by numeric or string key; O(n log n). */
  sortBy(keyFn: (item: Focus<T>) => number | string): void;
  /** Remove and return the first element; O(n). */
  shift(): T | undefined;
  /** Prepend an element at index 0; O(n). */
  unshift(value: T | Draft<T>): number;
  /** Standard linear splice; O(n). */
  splice(start: number, deleteCount?: number, ...items: Array<T | Draft<T>>): T[];
  /** Reverse elements in place; O(n). */
  reverse(): void;
}

/**
 * Mutable linear draft view passed as parameter 0 of a transaction body.
 * Preserves `Shared<T>` islands as ordinary values replaced by copying (`share(...)`).
 */
export type Draft<T> = T extends
  | number
  | boolean
  | string
  | null
  | undefined
  | ((...args: any[]) => any)
  ? T
  : T extends { readonly [__puiSharedBrand]: true; readonly [__puiSharedTarget]?: infer U }
    ? [U] extends [never]
      ? T
      : U extends readonly any[] | Map<any, any> | ReadonlyMap<any, any> | Set<any> | ReadonlySet<any>
        ? T
        : DraftSharedView<U>
    : T extends { readonly [__puiSharedBrand]: true }
      ? T
      : T extends readonly (infer U)[]
        ? DraftArray<U>
        : T extends object
          ? { -readonly [K in keyof T]: Draft<T[K]> } & { readonly [__puiDraftTarget]?: T }
          : T;

/** Recover the underlying model/slice type `T` from `Draft<T>`. */
export type UnwrapDraft<D> = D extends { readonly [__puiDraftTarget]?: infer T }
  ? Exclude<T, undefined>
  : D;

/** Value assignable both as plain `T` and inside `Draft<T>` replacements. */
export type Owned<T> = T & Draft<T>;

// ---------------------------------------------------------------------------
// Index views & array sources (Section 6.3 & Section 8)
// ---------------------------------------------------------------------------

/**
 * Borrowed index view produced by `select(array, { where?, order? })`.
 * Holds an `Int32Array` of indices owned by the runtime and zero model references (I1).
 */
export interface IndexView<T> {
  readonly [__puiIndexViewBrand]: true;
  readonly [__puiElemTarget]?: T;
  readonly source: unknown;
  readonly indices: Int32Array;
  readonly count: number;
}

export type ArraySource<T> =
  | FocusArray<T>
  | DraftArray<T>
  | IndexView<T>
  | readonly T[];

export interface SelectOptions<T> {
  readonly where?: (item: Focus<T>, index: number) => boolean;
  readonly order?: (a: Focus<T>, b: Focus<T>) => number;
}

// ---------------------------------------------------------------------------
// Numeric Workspaces (Section 3.5)
// ---------------------------------------------------------------------------

export type TypedArrayInstance =
  | Float32Array
  | Float64Array
  | Int32Array
  | Uint32Array
  | Int16Array
  | Uint16Array
  | Int8Array
  | Uint8Array
  | Uint8ClampedArray;

export interface NumericWorkspaceConstructor<T extends TypedArrayInstance = TypedArrayInstance> {
  new (length: number): T;
}

export type NumericWorkspace<T extends TypedArrayInstance = Float32Array> = T & {
  readonly __puiWorkspaceId?: number;
};

// ---------------------------------------------------------------------------
// Results, AsyncData, Ports, Effects (Fx) & Subscriptions (Sub)
// ---------------------------------------------------------------------------

export type Result<T, E = string> =
  | { readonly ok: true; readonly value: T }
  | { readonly ok: false; readonly error: E };

export type AsyncData<T, E = string> =
  | { status: "idle" }
  | { status: "loading" }
  | { status: "ready"; data: T }
  | { status: "error"; error: E };

export interface PortCommand<Args extends readonly unknown[] = readonly unknown[]> {
  readonly __kind: "command";
  readonly port: string;
  readonly op: string;
  readonly args: Args;
}

export interface PortRequest<
  Res = unknown,
  Err = string,
  Args extends readonly unknown[] = readonly unknown[],
> {
  readonly __kind: "request";
  readonly port: string;
  readonly op: string;
  readonly args: Args;
  readonly __res?: Res;
  readonly __err?: Err;
}

export interface PortStream<Event = unknown> {
  readonly __kind: "stream";
  readonly port: string;
  readonly op: string;
  readonly __event?: Event;
}

export interface CommandDescriptor<Args extends readonly unknown[]> {
  readonly __memberKind: "command";
  readonly __args?: Args;
}

export interface RequestDescriptor<Args extends readonly unknown[], Res, Err = string> {
  readonly __memberKind: "request";
  readonly __args?: Args;
  readonly __res?: Res;
  readonly __err?: Err;
}

export interface StreamDescriptor<Event> {
  readonly __memberKind: "stream";
  readonly __event?: Event;
}

export type AnyPortMemberDescriptor =
  | CommandDescriptor<readonly unknown[]>
  | RequestDescriptor<readonly unknown[], unknown, unknown>
  | StreamDescriptor<unknown>;

export type PortSchema = Record<string, AnyPortMemberDescriptor>;

export type PortDef<Name extends string, S extends PortSchema> = {
  readonly __portName: Name;
} & {
  readonly [K in keyof S]: S[K] extends CommandDescriptor<infer Args>
    ? (...args: Args) => PortCommand<Args>
    : S[K] extends RequestDescriptor<infer Args, infer Res, infer Err>
      ? (...args: Args) => PortRequest<Res, Err, Args>
      : S[K] extends StreamDescriptor<infer Event>
        ? PortStream<Event>
        : never;
};

/**
 * Command outlet optionally accepted as the final parameter of `tx(...)` (Section 4.1 & 10.2).
 */
export interface Fx {
  readonly [__puiFxBrand]: true;
  /** Emit a fire-and-forget command to a port after commit. */
  send<Args extends readonly unknown[]>(cmd: PortCommand<Args>): void;
  /** Issue a request to a port and dispatch the `Result<T, E>` on a later frame boundary. */
  request<Res, Err = string, Args extends readonly unknown[] = readonly unknown[]>(
    req: PortRequest<Res, Err, Args>,
    onResult: (result: Result<Res, Err>) => void,
  ): void;
  /** Run an effect closure after the transaction commits (`fx.run(() => ...)`). */
  run(effect: () => void): void;
}

export type ButtonTrigger = "press" | "release" | "hold" | "click";

/**
 * Declarative subscription builder passed to `subscriptions(m, sub)` (Section 11).
 */
export interface Sub {
  /** Periodic timer; callback receives virtual clock timestamp in milliseconds. */
  every(
    ms: number,
    handler: (nowMs: number) => void,
    options?: { readonly key?: number | string },
  ): void;
  /** One-shot timer; restarted whenever `restartOn` changes. */
  after(
    ms: number,
    handler: () => void,
    options?: { readonly restartOn?: number | string | boolean; readonly key?: number | string },
  ): void;
  /** Per-frame tick subscription; callback receives `(nowMs, dtMs)`. */
  frame(
    handler: (nowMs: number, dtMs: number) => void,
    options?: { readonly key?: number | string },
  ): void;
  /** Physical button/key subscription; `on` defaults to `"press"`. */
  button(
    name: string,
    handler: () => void,
    options?: { readonly on?: ButtonTrigger; readonly key?: number | string },
  ): void;
  /**
   * Subscribe to a port stream OR any ordinary `(notify) => unsubscribe` external source (`D21`).
   */
  listen<Event = void>(
    source: PortStream<Event> | ((notify: (event: Event) => void) => (() => void) | void),
    handler: (event: Event) => void,
    options?: { readonly key?: number | string },
  ): void;
  /** Cancellable in-flight request; cancels previous request when `restartOn` changes. */
  task<Res, Err = string, Args extends readonly unknown[] = readonly unknown[]>(
    req: PortRequest<Res, Err, Args>,
    handler: (result: Result<Res, Err>) => void,
    options?: { readonly restartOn?: number | string | boolean; readonly key?: number | string },
  ): void;
}

// ---------------------------------------------------------------------------
// Transactions (Section 4)
// ---------------------------------------------------------------------------

export type StripFx<Args extends unknown[]> = Args extends [...infer Init, Fx] ? Init : Args;

export type TxTarget<S> = Focus<S> | Draft<S> | S;

export interface Tx<S, Args extends unknown[] = []> {
  (target: TxTarget<S>, ...args: Args): void;
  readonly __puiTargetType?: S;
  readonly __puiTxId: number;
  readonly __puiTxName: string;
  readonly __puiHasFx: boolean;
  readonly __puiApply: (draft: Draft<S>, args: unknown[], fx: Fx) => void;
}

// ---------------------------------------------------------------------------
// Local Transient State (Section 9)
// ---------------------------------------------------------------------------

export type LocalScalar = number | boolean | string;
export type LocalRecord = Record<string, LocalScalar>;

type IsStringLiteralUnion<S extends string> = string extends S
  ? false
  : [S] extends [never]
    ? false
    : { [K in S]: [S] extends [K] ? false : true }[S] extends false
      ? false
      : true;

export type WidenLocalValue<V> = V extends boolean
  ? boolean
  : V extends number
    ? number
    : V extends string
      ? IsStringLiteralUnion<V> extends true
        ? V
        : string
      : V;

export type WidenLocalRecord<T extends Record<string, unknown>> = {
  -readonly [K in keyof T]: WidenLocalValue<T[K]>;
};

// ---------------------------------------------------------------------------
// JSX Elements, Slots, Styles & Built-in Component Props (Sections 5-8, 13-14)
// ---------------------------------------------------------------------------

export interface PuiElement {
  readonly __puiElement: true;
  readonly type: string | ((props: any) => PuiNode);
  readonly props: Record<string, unknown>;
  readonly key: number | string | null;
}

export type PuiNode =
  | PuiElement
  | string
  | number
  | boolean
  | null
  | undefined
  | readonly PuiNode[];

/**
 * Component children or named slot prop; parameterized slots `Slot<[A, B]>`
 * represent compile-time inlined render callbacks (Section 6.1).
 */
export type Slot<Args extends unknown[] = []> = Args extends []
  ? PuiNode
  : (...args: Args) => PuiNode;

export type SwipeDirection = "left" | "right" | "up" | "down";

export interface GestureEvent {
  /** Current logical viewport X coordinate. */
  readonly x: number;
  /** Current logical viewport Y coordinate. */
  readonly y: number;
  /** Logical X coordinate where the touch contact began. */
  readonly startX: number;
  /** Logical Y coordinate where the touch contact began. */
  readonly startY: number;
  /** Total X displacement `x - startX`. */
  readonly dx: number;
  /** Total Y displacement `y - startY`. */
  readonly dy: number;
  /** Instantaneous X velocity in px/ms. */
  readonly vx: number;
  /** Instantaneous Y velocity in px/ms. */
  readonly vy: number;
  /** Normalized horizontal ratio `[0, 1]` within the target element's hit region. */
  readonly ratioX: number;
  /** Normalized vertical ratio `[0, 1]` within the target element's hit region. */
  readonly ratioY: number;
}

export interface HitRect {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}

/**
 * Dynamic numeric and ABGR-color properties mapped directly to `ui.setProp`
 * (PocketJS `PROP` table, Section 13).
 */
export interface StyleProps {
  readonly width?: number;
  readonly height?: number;
  readonly minW?: number;
  readonly minH?: number;
  readonly maxW?: number;
  readonly maxH?: number;
  readonly paddingT?: number;
  readonly paddingR?: number;
  readonly paddingB?: number;
  readonly paddingL?: number;
  readonly marginT?: number;
  readonly marginR?: number;
  readonly marginB?: number;
  readonly marginL?: number;
  readonly gap?: number;
  readonly flexDir?: number;
  readonly justify?: number;
  readonly align?: number;
  readonly grow?: number;
  readonly shrink?: number;
  readonly basis?: number;
  readonly flexWrap?: number;
  readonly posType?: number;
  readonly insetT?: number;
  readonly insetR?: number;
  readonly insetB?: number;
  readonly insetL?: number;
  readonly display?: number;
  readonly overflow?: number;
  readonly zIndex?: number;
  readonly hitPass?: number;
  readonly contain?: number;
  readonly bgColor?: number;
  readonly gradFrom?: number;
  readonly gradTo?: number;
  readonly gradDir?: number;
  readonly radius?: number;
  readonly opacity?: number;
  readonly borderColor?: number;
  readonly borderWidth?: number;
  readonly shadow?: number;
  readonly bevelOuterLight?: number;
  readonly bevelOuterDark?: number;
  readonly bevelInnerLight?: number;
  readonly bevelInnerDark?: number;
  readonly bevelWidth?: number;
  readonly gradVia?: number;
  readonly gradViaPos?: number;
  readonly cursor?: number;
  readonly textColor?: number;
  readonly fontSlot?: number;
  readonly textAlign?: number;
  readonly lineHeight?: number;
  readonly tracking?: number;
  readonly textWrap?: number;
  readonly translateX?: number;
  readonly translateY?: number;
  readonly scale?: number;
  readonly rotate?: number;
  readonly scaleX?: number;
  readonly scaleY?: number;
  readonly originX?: number;
  readonly originY?: number;
  readonly rotateX?: number;
  readonly rotateY?: number;
  readonly translateZ?: number;
  readonly perspective?: number;
  readonly arcStart?: number;
  readonly arcSweep?: number;
  readonly arcWidth?: number;
  readonly skewX?: number;
}

export interface BaseElementProps {
  readonly class?: string;
  readonly style?: StyleProps;
  readonly focusable?: boolean;
  readonly debugName?: string;
  readonly hitRect?: HitRect;
  readonly onPress?: () => void;
  readonly onLongPress?: () => void;
  readonly onPanStart?: (event: GestureEvent) => void;
  readonly onPanMove?: (event: GestureEvent) => void;
  readonly onPanEnd?: (event: GestureEvent) => void;
  readonly onSwipe?: (direction: SwipeDirection, event: GestureEvent) => void;
  readonly onFocus?: () => void;
  readonly onBlur?: () => void;
}

export interface ViewProps extends BaseElementProps {
  readonly children?: PuiNode;
}

export type TextChild = string | number | boolean | null | undefined | PuiElement;

export interface TextProps extends BaseElementProps {
  readonly children?: TextChild | readonly TextChild[];
}

export interface ImageProps extends BaseElementProps {
  readonly src: string | number;
  readonly width?: number;
  readonly height?: number;
}

export interface TextInputProps extends BaseElementProps {
  readonly value: string;
  readonly placeholder?: string;
  readonly maxLength?: number;
  readonly password?: boolean;
  readonly disabled?: boolean;
  readonly onInput?: (value: string) => void;
  readonly onSubmit?: (value: string) => void;
}

export interface ScrollProps extends BaseElementProps {
  readonly direction?: "vertical" | "horizontal" | "both";
  readonly contentHeight?: number;
  readonly contentWidth?: number;
  readonly viewportHeight?: number;
  readonly viewportWidth?: number;
  readonly initialOffset?: number;
  readonly onScroll?: (offset: number) => void;
  readonly onEndReached?: (offset: number) => void;
  readonly endReachedThreshold?: number;
  readonly children?: PuiNode;
}

export interface SpriteProps extends BaseElementProps {
  readonly src: string | number;
  readonly frame?: number;
  readonly frameWidth?: number;
  readonly frameHeight?: number;
}

export interface SurfaceProps extends BaseElementProps {
  readonly surfaceId?: number;
  readonly width?: number;
  readonly height?: number;
  readonly children?: PuiNode;
}

// ---------------------------------------------------------------------------
// Control Flow & Regions (Sections 7 & 8)
// ---------------------------------------------------------------------------

export interface ShowProps<T> {
  readonly when: T;
  readonly fallback?: PuiNode;
  readonly keepAlive?: boolean;
  readonly children: PuiNode | ((value: NonNullable<T>) => PuiNode);
}

export interface SwitchProps {
  readonly fallback?: PuiNode;
  readonly children?: PuiNode;
}

export interface MatchProps<T> {
  readonly when: T;
  readonly keepAlive?: boolean;
  readonly children: PuiNode | ((value: NonNullable<T>) => PuiNode);
}

export interface ForProps<T> {
  readonly each: ArraySource<T>;
  readonly key: (item: Focus<T>, index: number) => number | string;
  readonly where?: (item: Focus<T>, index: number) => boolean;
  readonly order?: (a: Focus<T>, b: Focus<T>) => number;
  readonly fallback?: PuiNode;
  readonly children: (item: Focus<T>, index: number) => PuiNode;
}

export interface IndexNumericProps {
  readonly each: TypedArrayInstance | ArrayLike<number>;
  readonly fallback?: PuiNode;
  readonly children: (item: number, index: number) => PuiNode;
}

export interface IndexArrayProps<T> {
  readonly each: ArraySource<T>;
  readonly fallback?: PuiNode;
  readonly children: (item: Focus<T>, index: number) => PuiNode;
}

export interface PortalProps {
  readonly layer?: string;
  readonly children?: PuiNode;
}

export interface DeferProps {
  readonly delayFrames?: number;
  readonly fallback?: PuiNode;
  readonly children?: PuiNode;
}

export interface ErrorBoundaryProps {
  readonly fallback: PuiNode | ((error: string) => PuiNode);
  readonly children?: PuiNode;
}

// ---------------------------------------------------------------------------
// Theme, Error Recovery & Application Definition (Sections 2, 4.6, 13)
// ---------------------------------------------------------------------------

export interface GestureThresholds {
  readonly slopPx?: number;
  readonly longPressMs?: number;
  readonly swipeMinDistancePx?: number;
  readonly swipeMinVelocity?: number;
}

export interface ThemeConfig {
  readonly colors?: Readonly<Record<string, string | number>>;
  readonly spacing?: Readonly<Record<string, number>>;
  readonly fonts?: Readonly<Record<string, number>>;
  readonly keyframes?: Readonly<Record<string, Readonly<Record<string, StyleProps>>>>;
  readonly gestures?: GestureThresholds;
}

export interface ErrorInfo {
  readonly phase: "step" | "view" | "port" | "queue";
  readonly transaction?: string;
  readonly args?: readonly unknown[];
  readonly recovered: boolean;
}

export interface AppConfig<M> {
  readonly init: () => M;
  readonly view: (model: Focus<M>) => PuiNode;
  readonly subscriptions?: (model: Focus<M>, sub: Sub) => void;
  readonly onError?: (error: Error, info: ErrorInfo) => void;
  readonly schema?: number | string;
  readonly migrate?: (oldVersion: number | string, data: unknown) => M;
  /** Opt into cloning the model before each step. Defaults to checkpoint recovery. */
  readonly devAtomic?: boolean;
  readonly maxQueueSize?: number;
  readonly queueOverflow?: "drop-oldest" | "stop";
}

export interface AppDefinition<M> {
  readonly __puiApp: true;
  readonly config: AppConfig<M>;
  readonly schemaHash: string;
}

// ---------------------------------------------------------------------------
// Linear Application Protocol v1 Host Contract (docs/perceus-ui/protocol.md)
// ---------------------------------------------------------------------------

export type PortImplementation = Record<
  string,
  | ((...args: any[]) => unknown)
  | {
      readonly start: (emit: (...args: any[]) => void) => void;
      readonly stop: () => void;
    }
>;

export interface PuiMountedApp<M = unknown> {
  readonly version: 1;
  readonly schema: string;
  readonly devAtomic?: boolean;
  init(): M;
  pre(
    tick: number,
    buttons: number,
    touches: Uint32Array | null,
    hits: Int32Array | null,
  ): number;
  step(model: M, limit?: number): M;
  view(model: M): void;
  checkpoint(model: M): void;
  post(): number;
  recover(message: string): M;
  deliver(request: number, ok: boolean, value: unknown): void;
  encode(model: M): string;
  decode(text: string): M;
  snapshotWorkspaces?(): string;
  restoreWorkspaces?(rawJson: string): void;
  migrate?(oldSchema: string, encodedText: string): M;
  __pui_devtoolsSnapshot?(): string;
  __pui_qLen?(): number;
  __pui_onViewErr?(message: string, isView?: boolean): void;
}

export interface PuiHostUi {
  createNode(type: number): number;
  destroyNode(id: number): void;
  insertBefore(parent: number, child: number, anchor: number): void;
  removeChild(parent: number, child: number): void;
  setStyle(id: number, styleId: number): void;
  setProp(id: number, propId: number, value: number): void;
  animate?(
    id: number,
    propId: number,
    to: number,
    durMs: number,
    easing: number,
    delayMs: number,
  ): number;
  cancelAnim?(animId: number): void;
  setText(id: number, text: string): void;
  replaceText?(id: number, text: string): void;
  setImage(id: number, texture: number): void;
  /** Binds (or clears with `texture < 0` or `null`/`undefined`/empty bytes) an indexed 2D textured triangle mesh (`OP.setMesh`). */
  setMesh?(id: number, texture: number, data: ArrayBufferView | ArrayBuffer | null | undefined): void;
  setFocus(id: number): void;
  setActive(id: number, on: number): void;
  hitTest(x: number, y: number): number;
  hitTestBounds?(x: number, y: number): number;
  measureText(text: string, fontSlot: number): number;
  loadStyles?(buffer: ArrayBuffer | Uint8Array): void;
  getNodeBounds?(id: number): HitRect | null;
  flushCommands?(words: Int32Array, wordLen?: number): number;
  flushCommandBuffer?(ops: Float64Array, opWords: number, strings: readonly string[]): void;
  __styleId?(classString: string): number;
  __pui_mount<M>(app: PuiMountedApp<M>): void;
  __pui_ports?: Record<string, PortImplementation>;
  __pui_textures?: Record<string, number>;
  __buttons?: Readonly<Record<string, number>>;
  __viewport: { readonly w: number; readonly h: number };
  __tickHz: number;
  /** Default to atomic recovery in test hosts unless the app opts out. */
  __pui_devAtomic?: boolean;
}

declare global {
  // eslint-disable-next-line no-var
  var ui: PuiHostUi | undefined;
  // eslint-disable-next-line no-var
  var __pui_style_map: Record<string, number> | undefined;
  // eslint-disable-next-line no-var
  var __pui_style_transitions: readonly number[] | undefined;
  // eslint-disable-next-line no-var
  var __pui_compiled_schema: string | undefined;
  // eslint-disable-next-line no-var
  var __pui_aot_compiled: boolean | undefined;
  // eslint-disable-next-line no-var
  var __pui_devtools_enabled: boolean | undefined;
}
