import { createFor, createVaporApp, reactive } from "vue";
import { flushVueUpdates } from "./flush";
import {
  cx,
  initialHeroState,
  initialMusicState,
  initialStatsState,
  installMinimalDomShim,
  makeRowsRange,
  nextHeroTransition,
  nextMusicTransition,
  nextStatsTransition,
  printBenchChecksum,
  resetMirrorTree,
  rootMirror,
} from "../shared";

function mountVaporRoot(setup: () => unknown): { unmount(): void } {
  const app = (createVaporApp as any)({
    __vapor: true,
    setup,
  });
  app.mount(rootMirror);
  flushVueUpdates();
  return app;
}

function runHero(frames: number): void {
  const state = reactive(initialHeroState());
  const app = mountVaporRoot(() => (
    <view class={cx("w-full h-full p-4 flex-col gap-3", state.highContrast ? "bg-black" : "bg-slate-950")}>
      <view class="flex-row items-center justify-between">
        <text class="text-lg font-bold text-white">{`Hero #${state.ticks} · ${state.fps}fps`}</text>
        <text class={cx("text-xs font-bold", state.powerMode === 2 ? "text-emerald-400" : "text-slate-400")}>
          {`Heap ${state.heapKb}KB · Mode ${state.powerMode}`}
        </text>
      </view>
      <view class="flex-col gap-2">
        {createFor(
          () => state.cards,
          (cRef: any) => (
            <view
              class={cx(
                "px-3 py-2 rounded-lg flex-row items-center justify-between",
                cRef.value.online ? "bg-slate-900" : "bg-slate-800",
              )}
            >
              <text class="text-sm font-bold text-white">{cRef.value.name}</text>
              <text class={cx("text-xs", cRef.value.online ? "text-emerald-400" : "text-slate-400")}>
                {`${cRef.value.loadPct}%`}
              </text>
            </view>
          ),
          (c: any) => c.id,
        )}
      </view>
    </view>
  ));

  for (let f = 1; f <= frames; f++) {
    const tr = nextHeroTransition(state);
    state.ticks = tr.ticks;
    state.highContrast = tr.highContrast;
    state.powerMode = tr.powerMode;
    state.fps = tr.fps;
    state.heapKb = tr.heapKb;
    const card = state.cards[tr.cardIdx]!;
    card.loadPct = tr.nextLoadPct;
    card.online = tr.nextOnline;
    flushVueUpdates();
  }
  printBenchChecksum();
  app.unmount();
}

function runStats(frames: number): void {
  const state = reactive(initialStatsState());
  const app = mountVaporRoot(() => (
    <view class="w-full h-full p-3 flex-col gap-2 bg-slate-950">
      <view class="flex-row items-center justify-between">
        <text class="text-base font-bold text-white">{`Telemetry T${state.ticks}`}</text>
        <text class={cx("text-xs font-bold", state.alerts > 0 ? "text-amber-400" : "text-emerald-400")}>
          {`Alerts:${state.alerts} Peak:${state.peak}`}
        </text>
      </view>
      <view class="flex-col gap-1">
        {createFor(
          () => state.channels,
          (chRef: any) => (
            <view
              class={cx(
                "px-2 py-1 rounded flex-row items-center justify-between",
                chRef.value.hot ? "bg-amber-900" : "bg-slate-900",
              )}
            >
              <text class="text-xs text-slate-300">{`CH-${chRef.value.id}`}</text>
              <text class="text-xs font-bold text-white">{`${chRef.value.sample}mV`}</text>
            </view>
          ),
          (ch: any) => ch.id,
        )}
      </view>
    </view>
  ));

  for (let f = 1; f <= frames; f++) {
    const tr = nextStatsTransition(state);
    state.ticks = tr.ticks;
    state.alerts = tr.nextAlerts;
    state.peak = tr.nextPeak;
    const ch = state.channels[tr.channelIdx]!;
    ch.sample = tr.nextSample;
    ch.hot = tr.nextHot;
    flushVueUpdates();
  }
  printBenchChecksum();
  app.unmount();
}

function runMusic(frames: number): void {
  const state = reactive(initialMusicState());
  const app = mountVaporRoot(() => (
    <view class="w-full h-full p-4 flex-col gap-2 bg-slate-950">
      <view class="flex-row items-center justify-between">
        <text class="text-base font-bold text-emerald-400">
          {state.playing ? `PLAY ${state.elapsedSec}s` : `PAUSE ${state.elapsedSec}s`}
        </text>
        <text class="text-xs text-slate-400">{`Track #${state.activeTrackId} · Vol ${state.volume}`}</text>
      </view>
      <view class="flex-col gap-1">
        {createFor(
          () => state.tracks,
          (trRef: any) => (
            <view
              class={cx(
                "px-3 py-1.5 rounded flex-row items-center justify-between",
                trRef.value.id === state.activeTrackId ? "bg-emerald-900" : "bg-slate-900",
              )}
            >
              <text class="text-xs font-bold text-white">{`${trRef.value.id}. ${trRef.value.title}`}</text>
              <text class={cx("text-xs", trRef.value.liked ? "text-amber-400" : "text-slate-400")}>
                {trRef.value.liked ? "LIKED" : "NONE"}
              </text>
            </view>
          ),
          (tr: any) => tr.id,
        )}
      </view>
    </view>
  ));

  for (let f = 1; f <= frames; f++) {
    const tr = nextMusicTransition(state);
    state.ticks = tr.ticks;
    state.playing = tr.playing;
    state.elapsedSec = tr.elapsedSec;
    state.activeTrackId = tr.activeTrackId;
    state.volume = tr.volume;
    if (tr.toggledTrackIdx >= 0) {
      const item = state.tracks[tr.toggledTrackIdx]!;
      item.liked = !item.liked;
    }
    flushVueUpdates();
  }
  printBenchChecksum();
  app.unmount();
}

function runOp(op: string, rounds: number): void {
  const initialCount =
    op === "create-100" || op === "create-1000"
      ? 0
      : op === "remove-row"
        ? 100 + rounds
        : 100;
  let nextId = initialCount + 1;
  const state = reactive({
    selectedId: 0,
    rows: makeRowsRange(1, initialCount),
  });

  const app = mountVaporRoot(() => (
    <view class="w-full h-full p-2 flex-col gap-1 bg-slate-950">
      <text class="text-xs font-bold text-slate-400">{`Rows:${state.rows.length} Sel:${state.selectedId}`}</text>
      <view class="flex-col gap-0.5">
        {createFor(
          () => state.rows,
          (rRef: any) => (
            <view
              class={cx(
                "px-2 py-1 rounded flex-row items-center justify-between",
                rRef.value.id === state.selectedId ? "bg-blue-800" : "bg-slate-900",
              )}
            >
              <text class="text-xs text-white">{`R${rRef.value.id}:${rRef.value.score}`}</text>
            </view>
          ),
          (r: any) => r.id,
        )}
      </view>
    </view>
  ));

  if (op === "create-100" || op === "create-1000") {
    const n = op === "create-1000" ? 1000 : 100;
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        state.rows = [];
        state.selectedId = 0;
        flushVueUpdates();
      }
      state.rows = makeRowsRange(nextId, n);
      nextId += n;
      flushVueUpdates();
    }
  } else if (op === "replace-all") {
    for (let r = 1; r <= rounds; r++) {
      state.rows = makeRowsRange(nextId, 100);
      nextId += 100;
      flushVueUpdates();
    }
  } else if (op === "update-10th") {
    for (let r = 1; r <= rounds; r++) {
      for (let i = 0; i < state.rows.length; i += 10) {
        state.rows[i]!.score += 7;
      }
      flushVueUpdates();
    }
  } else if (op === "select-row") {
    for (let r = 1; r <= rounds; r++) {
      state.selectedId = state.rows[(r * 17) % state.rows.length]!.id;
      flushVueUpdates();
    }
  } else if (op === "swap-rows") {
    for (let r = 1; r <= rounds; r++) {
      const tmp = state.rows[1]!;
      state.rows[1] = state.rows[98]!;
      state.rows[98] = tmp;
      flushVueUpdates();
    }
  } else if (op === "remove-row") {
    for (let r = 1; r <= rounds; r++) {
      const idx = (r * 7) % state.rows.length;
      state.rows.splice(idx, 1);
      flushVueUpdates();
    }
  } else if (op === "append-100") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        state.rows.splice(100);
        flushVueUpdates();
      }
      const extra = makeRowsRange(nextId, 100);
      nextId += 100;
      state.rows.push(...extra);
      flushVueUpdates();
    }
  } else if (op === "clear-rows") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        state.rows = makeRowsRange(nextId, 100);
        nextId += 100;
        flushVueUpdates();
      }
      state.rows = [];
      state.selectedId = 0;
      flushVueUpdates();
    }
  }

  printBenchChecksum();
  app.unmount();
}

globalThis.__runControlWorkload = (workload: string, iterations: number) => {
  resetMirrorTree();
  installMinimalDomShim();
  if (workload === "cold-hero") runHero(0);
  else if (workload === "hero") runHero(iterations);
  else if (workload === "stats") runStats(iterations);
  else if (workload === "music") runMusic(iterations);
  else runOp(workload, iterations);
};
