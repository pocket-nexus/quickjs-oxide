import { useState } from "octane";
import { flushUniversalSync, mountOctaneRoot } from "./renderer";
import { Text, View } from "./primitives";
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

let setHeroExt: ((s: HeroState) => void) | null = null;
function OctaneHeroApp() {
  const [m, setM] = useState<HeroState>(() => initialHeroState());
  setHeroExt = setM;
  return (
    <View class={cx("w-full h-full p-4 flex-col gap-3", m.highContrast ? "bg-black" : "bg-slate-950")}>
      <View class="flex-row items-center justify-between">
        <Text class="text-lg font-bold text-white">{`Hero #${m.ticks} · ${m.fps}fps`}</Text>
        <Text class={cx("text-xs font-bold", m.powerMode === 2 ? "text-emerald-400" : "text-slate-400")}>
          {`Heap ${m.heapKb}KB · Mode ${m.powerMode}`}
        </Text>
      </View>
      <View class="flex-col gap-2">
        {m.cards.map((c) => (
          <View
            key={c.id}
            class={cx(
              "px-3 py-2 rounded-lg flex-row items-center justify-between",
              c.online ? "bg-slate-900" : "bg-slate-800",
            )}
          >
            <Text class="text-sm font-bold text-white">{c.name}</Text>
            <Text class={cx("text-xs", c.online ? "text-emerald-400" : "text-slate-400")}>{`${c.loadPct}%`}</Text>
          </View>
        ))}
      </View>
    </View>
  );
}

let setStatsExt: ((s: StatsState) => void) | null = null;
function OctaneStatsApp() {
  const [m, setM] = useState<StatsState>(() => initialStatsState());
  setStatsExt = setM;
  return (
    <View class="w-full h-full p-3 flex-col gap-2 bg-slate-950">
      <View class="flex-row items-center justify-between">
        <Text class="text-base font-bold text-white">{`Telemetry T${m.ticks}`}</Text>
        <Text class={cx("text-xs font-bold", m.alerts > 0 ? "text-amber-400" : "text-emerald-400")}>
          {`Alerts:${m.alerts} Peak:${m.peak}`}
        </Text>
      </View>
      <View class="flex-col gap-1">
        {m.channels.map((ch) => (
          <View
            key={ch.id}
            class={cx(
              "px-2 py-1 rounded flex-row items-center justify-between",
              ch.hot ? "bg-amber-900" : "bg-slate-900",
            )}
          >
            <Text class="text-xs text-slate-300">{`CH-${ch.id}`}</Text>
            <Text class="text-xs font-bold text-white">{`${ch.sample}mV`}</Text>
          </View>
        ))}
      </View>
    </View>
  );
}

let setMusicExt: ((s: MusicState) => void) | null = null;
function OctaneMusicApp() {
  const [m, setM] = useState<MusicState>(() => initialMusicState());
  setMusicExt = setM;
  return (
    <View class="w-full h-full p-4 flex-col gap-2 bg-slate-950">
      <View class="flex-row items-center justify-between">
        <Text class="text-base font-bold text-emerald-400">
          {m.playing ? `PLAY ${m.elapsedSec}s` : `PAUSE ${m.elapsedSec}s`}
        </Text>
        <Text class="text-xs text-slate-400">{`Track #${m.activeTrackId} · Vol ${m.volume}`}</Text>
      </View>
      <View class="flex-col gap-1">
        {m.tracks.map((tr) => (
          <View
            key={tr.id}
            class={cx(
              "px-3 py-1.5 rounded flex-row items-center justify-between",
              tr.id === m.activeTrackId ? "bg-emerald-900" : "bg-slate-900",
            )}
          >
            <Text class="text-xs font-bold text-white">{`${tr.id}. ${tr.title}`}</Text>
            <Text class={cx("text-xs", tr.liked ? "text-amber-400" : "text-slate-400")}>
              {tr.liked ? "LIKED" : "NONE"}
            </Text>
          </View>
        ))}
      </View>
    </View>
  );
}

interface OpsState {
  rows: OpRowData[];
  selectedId: number;
}
let initialOpsBootstrap: OpsState = { rows: [], selectedId: 0 };
let setOpsExt: ((s: OpsState) => void) | null = null;
function OctaneOpsApp() {
  const [m, setM] = useState<OpsState>(() => initialOpsBootstrap);
  setOpsExt = setM;
  return (
    <View class="w-full h-full p-2 flex-col gap-1 bg-slate-950">
      <Text class="text-xs font-bold text-slate-400">{`Rows:${m.rows.length} Sel:${m.selectedId}`}</Text>
      <View class="flex-col gap-0.5">
        {m.rows.map((r) => (
          <View
            key={r.id}
            class={cx(
              "px-2 py-1 rounded flex-row items-center justify-between",
              r.id === m.selectedId ? "bg-blue-800" : "bg-slate-900",
            )}
          >
            <Text class="text-xs text-white">{`R${r.id}:${r.score}`}</Text>
          </View>
        ))}
      </View>
    </View>
  );
}

function runHero(frames: number): void {
  const uroot = mountOctaneRoot(OctaneHeroApp as any, rootMirror);
  let state = initialHeroState();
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
    flushUniversalSync(() => {
      setHeroExt!(state);
    });
  }
  printBenchChecksum();
  uroot.unmount();
}

function runStats(frames: number): void {
  const uroot = mountOctaneRoot(OctaneStatsApp as any, rootMirror);
  let state = initialStatsState();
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
    flushUniversalSync(() => {
      setStatsExt!(state);
    });
  }
  printBenchChecksum();
  uroot.unmount();
}

function runMusic(frames: number): void {
  const uroot = mountOctaneRoot(OctaneMusicApp as any, rootMirror);
  let state = initialMusicState();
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
    flushUniversalSync(() => {
      setMusicExt!(state);
    });
  }
  printBenchChecksum();
  uroot.unmount();
}

function runOp(op: string, rounds: number): void {
  const initialCount =
    op === "create-100" || op === "create-1000"
      ? 0
      : op === "remove-row"
        ? 100 + rounds
        : 100;
  let nextId = initialCount + 1;
  let rows = makeRowsRange(1, initialCount);
  let selectedId = 0;
  initialOpsBootstrap = { rows, selectedId };
  const uroot = mountOctaneRoot(OctaneOpsApp as any, rootMirror);
  const commit = () => {
    flushUniversalSync(() => {
      setOpsExt!({ rows, selectedId });
    });
  };

  if (op === "create-100" || op === "create-1000") {
    const n = op === "create-1000" ? 1000 : 100;
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        rows = [];
        selectedId = 0;
        commit();
      }
      rows = makeRowsRange(nextId, n);
      nextId += n;
      commit();
    }
  } else if (op === "replace-all") {
    for (let r = 1; r <= rounds; r++) {
      rows = makeRowsRange(nextId, 100);
      nextId += 100;
      commit();
    }
  } else if (op === "update-10th") {
    for (let r = 1; r <= rounds; r++) {
      const next = rows.slice();
      for (let i = 0; i < next.length; i += 10) {
        next[i] = { id: next[i]!.id, score: next[i]!.score + 7 };
      }
      rows = next;
      commit();
    }
  } else if (op === "select-row") {
    for (let r = 1; r <= rounds; r++) {
      selectedId = rows[(r * 17) % rows.length]!.id;
      commit();
    }
  } else if (op === "swap-rows") {
    for (let r = 1; r <= rounds; r++) {
      const next = rows.slice();
      const tmp = next[1]!;
      next[1] = next[98]!;
      next[98] = tmp;
      rows = next;
      commit();
    }
  } else if (op === "remove-row") {
    for (let r = 1; r <= rounds; r++) {
      const idx = (r * 7) % rows.length;
      rows = rows.slice(0, idx).concat(rows.slice(idx + 1));
      commit();
    }
  } else if (op === "append-100") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        rows = rows.slice(0, 100);
        commit();
      }
      const extra = makeRowsRange(nextId, 100);
      nextId += 100;
      rows = rows.concat(extra);
      commit();
    }
  } else if (op === "clear-rows") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        rows = makeRowsRange(nextId, 100);
        nextId += 100;
        commit();
      }
      rows = [];
      selectedId = 0;
      commit();
    }
  }

  printBenchChecksum();
  uroot.unmount();
}

globalThis.__runControlWorkload = (workload: string, iterations: number) => {
  resetMirrorTree();
  if (workload === "cold-hero") runHero(0);
  else if (workload === "hero") runHero(iterations);
  else if (workload === "stats") runStats(iterations);
  else if (workload === "music") runMusic(iterations);
  else runOp(workload, iterations);
};
