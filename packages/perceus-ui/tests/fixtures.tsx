/** @jsxImportSource perceus-ui */
/**
 * TSX test fixture applications exercised by `packages/perceus-ui/tests/kernel.test.ts`.
 */

import {
  Defer,
  ErrorBoundary,
  For,
  Scroll,
  Show,
  Text,
  TextInput,
  View,
  buffer,
  command,
  defineApp,
  local,
  port,
  stream,
  tx,
  type Draft,
  type ErrorInfo,
  type Focus,
  type Fx,
  type Sub,
} from "perceus-ui";
import {
  FocusGrid,
  FocusScope,
  Modal,
  OnScreenKeyboard,
  Slider,
  VirtualList,
} from "perceus-ui/kit";

// 1. Flat-record splitting fixture
export interface FlatSampleModel {
  x: number;
  label: string;
}

export const applyFlatPayload = tx(
  (
    m: Draft<FlatSampleModel>,
    payload: { readonly dx: number; readonly tag: string; readonly extra?: { readonly a: readonly number[] } },
  ) => {
    m.x += payload.dx + (payload.extra ? payload.extra.a.length : 0);
    m.label = payload.tag;
  },
);

export const flatRecordApp = defineApp({
  init: (): FlatSampleModel => ({ x: 10, label: "init" }),
  view: (m) => (
    <View>
      <View
        debugName="btn-flat"
        onPress={() => applyFlatPayload(m, { dx: 15, tag: "split-ok" })}
      >
        <Text>{`${m.label}:${m.x}`}</Text>
      </View>
      <View
        debugName="btn-nested-plain"
        onPress={() =>
          applyFlatPayload(m, { dx: 3, tag: "nested-ok", extra: { a: [1, 2] } })
        }
      >
        <Text>nested</Text>
      </View>
    </View>
  ),
});

// 2. Row-key lens removal safety fixture
export interface KeyedRowItem {
  id: number;
  active: boolean;
}

export interface KeyedRowListModel {
  items: KeyedRowItem[];
}

export const removeRowById = tx((m: Draft<KeyedRowListModel>, id: number) => {
  m.items.removeWhere((it) => it.id === id);
});

export const flipKeyedItem = tx((it: Draft<KeyedRowItem>) => {
  it.active = !it.active;
});

export const staleRowSafetyApp = defineApp({
  init: (): KeyedRowListModel => ({
    items: [
      { id: 10, active: false },
      { id: 20, active: false },
    ],
  }),
  view: (m) => (
    <View>
      <For each={m.items} key={(it) => it.id}>
        {(item) => (
          <View
            debugName={`both-${item.id}`}
            onPress={() => {
              removeRowById(m, item.id);
              flipKeyedItem(item);
            }}
          >
            <Text>{`${item.id}:${item.active ? "ON" : "OFF"}`}</Text>
          </View>
        )}
      </For>
    </View>
  ),
});

// 3. Subscriptions, stream refcounting & idle skipping fixture
export const TestPulsePort = port("test.pulse", {
  ticks: stream<number>(),
});

export interface SubFixtureModel {
  listenOn: boolean;
  periodicOn: boolean;
  events: number;
  periodicHits: number;
}

const toggleSubListen = tx((m: Draft<SubFixtureModel>) => {
  m.listenOn = !m.listenOn;
});

const toggleSubPeriodic = tx((m: Draft<SubFixtureModel>) => {
  m.periodicOn = !m.periodicOn;
});

const onSubPulse = tx((m: Draft<SubFixtureModel>, v: number) => {
  m.events += v;
});

const onSubPeriodic = tx((m: Draft<SubFixtureModel>) => {
  m.periodicHits += 1;
});

export const subscriptionLifecycleApp = defineApp({
  init: (): SubFixtureModel => ({
    listenOn: false,
    periodicOn: false,
    events: 0,
    periodicHits: 0,
  }),
  subscriptions(m: Focus<SubFixtureModel>, sub: Sub) {
    if (m.listenOn) {
      sub.listen(TestPulsePort.ticks, (n) => onSubPulse(m, n));
    }
    if (m.periodicOn) {
      sub.every(200, () => onSubPeriodic(m));
    }
  },
  view: (m) => (
    <View>
      <View debugName="btn-listen" onPress={() => toggleSubListen(m)}>
        <Text>{`E:${m.events}`}</Text>
      </View>
      <View debugName="btn-periodic" onPress={() => toggleSubPeriodic(m)}>
        <Text>{`P:${m.periodicHits}`}</Text>
      </View>
    </View>
  ),
});

export function createInvalidLoopSubApp(onError: (err: Error) => void) {
  return defineApp({
    init: () => ({ n: 2 }),
    onError: (e) => onError(e),
    subscriptions(m, sub) {
      for (let i = 0; i < m.n; i++) {
        sub.every(100, () => {});
      }
    },
    view: () => <Text>bad</Text>,
  });
}

// 4. Gestures, VirtualList, FocusGrid, Defer, OSK & Atomic Recovery fixture
export const fixtureWorkspace = buffer(Float32Array, 4);

const DummyPort = port("dummy.p", {
  ping: command<[n: number]>(),
});

export interface RichFixtureModel {
  value: number;
  swiped: string;
  longPressed: boolean;
  modalOpen: boolean;
  text: string;
  rows: Array<{ id: number; name: string }>;
}

const setRichVal = tx((m: Draft<RichFixtureModel>, v: number) => {
  m.value = v;
  fixtureWorkspace[0] = v;
});

const setRichSwipe = tx((m: Draft<RichFixtureModel>, dir: string) => {
  m.swiped = dir;
});

const markRichLong = tx((m: Draft<RichFixtureModel>) => {
  m.longPressed = true;
});

const setRichText = tx((m: Draft<RichFixtureModel>, s: string) => {
  m.text = s;
});

const setRichModal = tx((m: Draft<RichFixtureModel>, open: boolean) => {
  m.modalOpen = open;
});

const crashingRichTx = tx(
  (m: Draft<RichFixtureModel>, shouldFail: boolean, fx: Fx) => {
    m.value = 999;
    fixtureWorkspace[0] = 999;
    fx.send(DummyPort.ping(999));
    if (shouldFail) {
      throw new Error("Intentional transaction crash");
    }
  },
);

export function createRichKitFixtureApp(onError: (info: ErrorInfo) => void) {
  return defineApp({
    init: (): RichFixtureModel => ({
      value: 20,
      swiped: "none",
      longPressed: false,
      modalOpen: false,
      text: "",
      rows: Array.from({ length: 200 }, (_, i) => ({
        id: i + 1,
        name: `Row-${i + 1}`,
      })),
    }),
    onError: (_err, info) => onError(info),
    view: (m) => {
      const ui = local({ submitted: false });
      return (
        <View
          debugName="gesture-pad"
          onLongPress={() => markRichLong(m)}
          onSwipe={(dir) => setRichSwipe(m, dir)}
        >
          <TextInput
            debugName="main-input"
            value={m.text}
            onInput={(v) => setRichText(m, v)}
            onSubmit={() => {
              ui.submitted = true;
            }}
          />
          <Text>{ui.submitted ? `SUBMITTED:${m.text}` : `DRAFT:${m.text}`}</Text>
          <OnScreenKeyboard />

          <Slider
            value={m.value}
            min={0}
            max={100}
            width={100}
            hitRect={{ x: 0, y: 0, w: 100, h: 24 }}
            debugName="val-slider"
            onChange={(v) => setRichVal(m, v)}
          />

          <FocusGrid columns={2}>
            <View focusable debugName="g-0" onPress={() => setRichVal(m, 11)}>
              <Text>G0</Text>
            </View>
            <View focusable debugName="g-1" onPress={() => setRichVal(m, 22)}>
              <Text>G1</Text>
            </View>
            <View focusable debugName="g-2" onPress={() => setRichVal(m, 33)}>
              <Text>G2</Text>
            </View>
            <View focusable debugName="g-3" onPress={() => setRichVal(m, 44)}>
              <Text>G3</Text>
            </View>
          </FocusGrid>

          <View debugName="btn-crash" onPress={() => crashingRichTx(m, true)}>
            <Text>Crash</Text>
          </View>
          <View debugName="btn-modal" onPress={() => setRichModal(m, true)}>
            <Text>OpenModal</Text>
          </View>

          <Defer delayFrames={2} fallback={<Text>Deferring...</Text>}>
            <Text>DeferredReady!</Text>
          </Defer>

          <VirtualList
            each={m.rows}
            key={(r) => r.id}
            rowHeight={20}
            viewportHeight={60}
            overscan={1}
            debugName="vlist"
          >
            {(row) => <Text>{row.name}</Text>}
          </VirtualList>

          <Modal
            open={m.modalOpen}
            title="Scoped Modal"
            onClose={() => setRichModal(m, false)}
          >
            <FocusScope trap>
              <View
                focusable
                debugName="modal-ok"
                onPress={() => setRichModal(m, false)}
              >
                <Text>ModalOK</Text>
              </View>
            </FocusScope>
          </Modal>
        </View>
      );
    },
  });
}

function BoomChild(props: { boom: boolean }) {
  if (props.boom) {
    throw new Error("BadChild");
  }
  return <Text>Safe</Text>;
}

// 5. Scroll physics & ErrorBoundary fixture
export function createScrollAndBoundaryApp(
  onScroll: (off: number) => void,
  onEnd: () => void,
) {
  return defineApp({
    init: () => ({ boom: true }),
    view: (m) => (
      <View>
        <Scroll
          viewportHeight={100}
          contentHeight={400}
          debugName="scroller"
          onScroll={onScroll}
          onEndReached={onEnd}
        >
          <Text>Scrollable Content</Text>
        </Scroll>
        <ErrorBoundary fallback={(msg) => <Text>{`Caught:${msg}`}</Text>}>
          <BoomChild boom={m.boom} />
        </ErrorBoundary>
      </View>
    ),
  });
}

// 6. Layer 3 Differential Reference App
export interface DiffModel {
  n: number;
  showExtra: boolean;
}

const stepDiff = tx((m: Draft<DiffModel>) => {
  m.n += 3;
  m.showExtra = !m.showExtra;
});

export const differentialRefApp = defineApp({
  init: (): DiffModel => ({ n: 1, showExtra: false }),
  view: (m) => (
    <View class="p-2 bg-black">
      <View debugName="btn" onPress={() => stepDiff(m)}>
        <Text class="text-white">{`Val=${m.n}`}</Text>
      </View>
      <Show when={m.showExtra} fallback={<Text>Closed</Text>}>
        <Text>Opened</Text>
      </Show>
    </View>
  ),
});

// 7. Reference Backend (D17-D19) permissive speed forms, PUI311 Focus protection, and Layer 7 impurity catch
export interface PermItem {
  id: number;
  rank: number;
}

export interface PermModel {
  items: PermItem[];
}

export function createPermissiveViewApp(onFocusWriteError: (msg: string) => void) {
  return defineApp({
    init: (): PermModel => ({
      items: [
        { id: 1, rank: 20 },
        { id: 2, rank: 10 },
      ],
    }),
    view(m: Focus<PermModel>) {
      const ui = local({ history: ["boot"] });
      const sortedLabels = (m.items as unknown as readonly PermItem[])
        .slice()
        .sort((a, b) => a.rank - b.rank)
        .map((it) => `${it.id}:${it.rank}`)
        .join(",");
      return (
        <View>
          <View
            debugName="btn-push-local"
            onPress={() => {
              ui.history = [...ui.history, "tap"];
            }}
          >
            <Text>{`${sortedLabels}|${ui.history.join("+")}`}</Text>
          </View>
          <View
            debugName="btn-bad-focus-write"
            onPress={() => {
              try {
                (m as any).items = [];
              } catch (e) {
                onFocusWriteError((e as Error).message);
              }
            }}
          >
            <Text>bad</Text>
          </View>
        </View>
      );
    },
  });
}

export function createIllegalSortInViewApp(onError: (msg: string) => void) {
  return defineApp({
    init: (): PermModel => ({
      items: [
        { id: 1, rank: 2 },
        { id: 2, rank: 1 },
      ],
    }),
    onError: (e) => onError(e.message),
    view(m: Focus<PermModel>) {
      (m.items as unknown as PermItem[]).sort((a, b) => a.rank - b.rank);
      return <Text>never</Text>;
    },
  });
}

const bumpImpureBase = tx((m: Draft<{ base: number }>) => {
  m.base += 1;
});

export function createImpureHelperApp(impureFn: (x: number) => number) {
  return defineApp({
    init: () => ({ base: 10 }),
    view: (m) => (
      <View debugName="btn-impure" onPress={() => bumpImpureBase(m)}>
        <Text>{`Out:${impureFn(m.base)}`}</Text>
      </View>
    ),
  });
}
