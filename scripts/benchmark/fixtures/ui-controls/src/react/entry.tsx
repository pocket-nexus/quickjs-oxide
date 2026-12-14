/** @jsxImportSource react */
import { createReactRoot } from "./renderer";
import {
  cx,
  initialHeroState,
  initialMusicState,
  initialStatsState,
  makeRowsRange,
  nextHeroTransition,
  nextMusicTransition,
  nextStatsTransition,
  printBenchChecksum,
  resetMirrorTree,
  rootMirror,
  type HeroState,
  type MusicState,
  type OpRowData,
  type StatsState,
} from "../shared";

function HeroView({ m }: { m: HeroState }) {
  return (
    <view class={cx("w-full h-full p-4 flex-col gap-3", m.highContrast ? "bg-black" : "bg-slate-950")}>
      <view class="flex-row items-center justify-between">
        <text class="text-lg font-bold text-white">{`Hero #${m.ticks} · ${m.fps}fps`}</text>
        <text class={cx("text-xs font-bold", m.powerMode === 2 ? "text-emerald-400" : "text-slate-400")}>
          {`Heap ${m.heapKb}KB · Mode ${m.powerMode}`}
        </text>
      </view>
      <view class="flex-col gap-2">
        {m.cards.map((c) => (
          <view
            key={c.id}
            class={cx(
              "px-3 py-2 rounded-lg flex-row items-center justify-between",
              c.online ? "bg-slate-900" : "bg-slate-800",
            )}
          >
            <text class="text-sm font-bold text-white">{c.name}</text>
            <text class={cx("text-xs", c.online ? "text-emerald-400" : "text-slate-400")}>{`${c.loadPct}%`}</text>
          </view>
        ))}
      </view>
    </view>
  );
}

function StatsView({ m }: { m: StatsState }) {
  return (
    <view class="w-full h-full p-3 flex-col gap-2 bg-slate-950">
      <view class="flex-row items-center justify-between">
        <text class="text-base font-bold text-white">{`Telemetry T${m.ticks}`}</text>
        <text class={cx("text-xs font-bold", m.alerts > 0 ? "text-amber-400" : "text-emerald-400")}>
          {`Alerts:${m.alerts} Peak:${m.peak}`}
        </text>
      </view>
      <view class="flex-col gap-1">
        {m.channels.map((ch) => (
          <view
            key={ch.id}
            class={cx(
              "px-2 py-1 rounded flex-row items-center justify-between",
              ch.hot ? "bg-amber-900" : "bg-slate-900",
            )}
          >
            <text class="text-xs text-slate-300">{`CH-${ch.id}`}</text>
            <text class="text-xs font-bold text-white">{`${ch.sample}mV`}</text>
          </view>
        ))}
      </view>
    </view>
  );
}

function MusicView({ m }: { m: MusicState }) {
  return (
    <view class="w-full h-full p-4 flex-col gap-2 bg-slate-950">
      <view class="flex-row items-center justify-between">
        <text class="text-base font-bold text-emerald-400">
          {m.playing ? `PLAY ${m.elapsedSec}s` : `PAUSE ${m.elapsedSec}s`}
        </text>
        <text class="text-xs text-slate-400">{`Track #${m.activeTrackId} · Vol ${m.volume}`}</text>
      </view>
      <view class="flex-col gap-1">
        {m.tracks.map((tr) => (
          <view
            key={tr.id}
            class={cx(
              "px-3 py-1.5 rounded flex-row items-center justify-between",
              tr.id === m.activeTrackId ? "bg-emerald-900" : "bg-slate-900",
            )}
          >
            <text class="text-xs font-bold text-white">{`${tr.id}. ${tr.title}`}</text>
            <text class={cx("text-xs", tr.liked ? "text-amber-400" : "text-slate-400")}>
              {tr.liked ? "LIKED" : "NONE"}
            </text>
          </view>
        ))}
      </view>
    </view>
  );
}

function OpsView({ rows, selectedId }: { rows: OpRowData[]; selectedId: number }) {
  return (
    <view class="w-full h-full p-2 flex-col gap-1 bg-slate-950">
      <text class="text-xs font-bold text-slate-400">{`Rows:${rows.length} Sel:${selectedId}`}</text>
      <view class="flex-col gap-0.5">
        {rows.map((r) => (
          <view
            key={r.id}
            class={cx(
              "px-2 py-1 rounded flex-row items-center justify-between",
              r.id === selectedId ? "bg-blue-800" : "bg-slate-900",
            )}
          >
            <text class="text-xs text-white">{`R${r.id}:${r.score}`}</text>
          </view>
        ))}
      </view>
    </view>
  );
}

function runHero(frames: number): void {
  const root = createReactRoot(rootMirror);
  let state = initialHeroState();
  root.renderSync(<HeroView m={state} />);
  for (let f = 1; f <= frames; f++) {
    const tr = nextHeroTransition(state);
    const nextCards = state.cards.slice();
    nextCards[tr.cardIdx] = {
      ...nextCards[tr.cardIdx]!,
      loadPct: tr.nextLoadPct,
      online: tr.nextOnline,
    };
    state = {
      ticks: tr.ticks,
      highContrast: tr.highContrast,
      powerMode: tr.powerMode,
      fps: tr.fps,
      heapKb: tr.heapKb,
      cards: nextCards,
    };
    root.renderSync(<HeroView m={state} />);
  }
  printBenchChecksum();
  root.unmount();
}

function runStats(frames: number): void {
  const root = createReactRoot(rootMirror);
  let state = initialStatsState();
  root.renderSync(<StatsView m={state} />);
  for (let f = 1; f <= frames; f++) {
    const tr = nextStatsTransition(state);
    const nextCh = state.channels.slice();
    nextCh[tr.channelIdx] = {
      ...nextCh[tr.channelIdx]!,
      sample: tr.nextSample,
      hot: tr.nextHot,
    };
    state = {
      ticks: tr.ticks,
      alerts: tr.nextAlerts,
      peak: tr.nextPeak,
      channels: nextCh,
    };
    root.renderSync(<StatsView m={state} />);
  }
  printBenchChecksum();
  root.unmount();
}

function runMusic(frames: number): void {
  const root = createReactRoot(rootMirror);
  let state = initialMusicState();
  root.renderSync(<MusicView m={state} />);
  for (let f = 1; f <= frames; f++) {
    const tr = nextMusicTransition(state);
    let nextTracks = state.tracks;
    if (tr.toggledTrackIdx >= 0) {
      nextTracks = state.tracks.slice();
      const old = nextTracks[tr.toggledTrackIdx]!;
      nextTracks[tr.toggledTrackIdx] = { ...old, liked: !old.liked };
    }
    state = {
      ticks: tr.ticks,
      playing: tr.playing,
      elapsedSec: tr.elapsedSec,
      activeTrackId: tr.activeTrackId,
      volume: tr.volume,
      tracks: nextTracks,
    };
    root.renderSync(<MusicView m={state} />);
  }
  printBenchChecksum();
  root.unmount();
}

function runOp(op: string, rounds: number): void {
  const root = createReactRoot(rootMirror);
  const initialCount =
    op === "create-100" || op === "create-1000"
      ? 0
      : op === "remove-row"
        ? 100 + rounds
        : 100;
  let nextId = initialCount + 1;
  let rows = makeRowsRange(1, initialCount);
  let selectedId = 0;
  root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);

  if (op === "create-100" || op === "create-1000") {
    const n = op === "create-1000" ? 1000 : 100;
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        rows = [];
        selectedId = 0;
        root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
      }
      rows = makeRowsRange(nextId, n);
      nextId += n;
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  } else if (op === "replace-all") {
    for (let r = 1; r <= rounds; r++) {
      rows = makeRowsRange(nextId, 100);
      nextId += 100;
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  } else if (op === "update-10th") {
    for (let r = 1; r <= rounds; r++) {
      const next = rows.slice();
      for (let i = 0; i < next.length; i += 10) {
        next[i] = { id: next[i]!.id, score: next[i]!.score + 7 };
      }
      rows = next;
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  } else if (op === "select-row") {
    for (let r = 1; r <= rounds; r++) {
      selectedId = rows[(r * 17) % rows.length]!.id;
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  } else if (op === "swap-rows") {
    for (let r = 1; r <= rounds; r++) {
      const next = rows.slice();
      const tmp = next[1]!;
      next[1] = next[98]!;
      next[98] = tmp;
      rows = next;
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  } else if (op === "remove-row") {
    for (let r = 1; r <= rounds; r++) {
      const idx = (r * 7) % rows.length;
      rows = rows.slice(0, idx).concat(rows.slice(idx + 1));
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  } else if (op === "append-100") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        rows = rows.slice(0, 100);
        root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
      }
      const extra = makeRowsRange(nextId, 100);
      nextId += 100;
      rows = rows.concat(extra);
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  } else if (op === "clear-rows") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        rows = makeRowsRange(nextId, 100);
        nextId += 100;
        root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
      }
      rows = [];
      selectedId = 0;
      root.renderSync(<OpsView rows={rows} selectedId={selectedId} />);
    }
  }

  printBenchChecksum();
  root.unmount();
}

declare global {
  namespace JSX {
    interface IntrinsicElements {
      view: { class?: string; key?: number | string; children?: any };
      text: { class?: string; key?: number | string; children?: any };
    }
  }
}

globalThis.__runControlWorkload = (workload: string, iterations: number) => {
  resetMirrorTree();
  if (workload === "cold-hero") runHero(0);
  else if (workload === "hero") runHero(iterations);
  else if (workload === "stats") runStats(iterations);
  else if (workload === "music") runMusic(iterations);
  else runOp(workload, iterations);
};
