import { For, batch, createSignal } from "solid-js";
import { render } from "./renderer";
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
} from "../shared";

function runHero(frames: number): void {
  const init = initialHeroState();
  const [ticks, setTicks] = createSignal(init.ticks);
  const [highContrast, setHighContrast] = createSignal(init.highContrast);
  const [powerMode, setPowerMode] = createSignal(init.powerMode);
  const [fps, setFps] = createSignal(init.fps);
  const [heapKb, setHeapKb] = createSignal(init.heapKb);

  const cardSigs = init.cards.map((c) => {
    const [loadPct, setLoadPct] = createSignal(c.loadPct);
    const [online, setOnline] = createSignal(c.online);
    return { id: c.id, name: c.name, loadPct, setLoadPct, online, setOnline };
  });
  const [cards] = createSignal(cardSigs);

  const dispose = render(
    () => (
      <view class={cx("w-full h-full p-4 flex-col gap-3", highContrast() ? "bg-black" : "bg-slate-950")}>
        <view class="flex-row items-center justify-between">
          <text class="text-lg font-bold text-white">{`Hero #${ticks()} · ${fps()}fps`}</text>
          <text class={cx("text-xs font-bold", powerMode() === 2 ? "text-emerald-400" : "text-slate-400")}>
            {`Heap ${heapKb()}KB · Mode ${powerMode()}`}
          </text>
        </view>
        <view class="flex-col gap-2">
          <For each={cards()}>
            {(c) => (
              <view class={cx("px-3 py-2 rounded-lg flex-row items-center justify-between", c.online() ? "bg-slate-900" : "bg-slate-800")}>
                <text class="text-sm font-bold text-white">{c.name}</text>
                <text class={cx("text-xs", c.online() ? "text-emerald-400" : "text-slate-400")}>{`${c.loadPct()}%`}</text>
              </view>
            )}
          </For>
        </view>
      </view>
    ),
    rootMirror,
  );

  let shadow = init;
  for (let f = 1; f <= frames; f++) {
    const tr = nextHeroTransition(shadow);
    shadow.ticks = tr.ticks;
    shadow.highContrast = tr.highContrast;
    shadow.powerMode = tr.powerMode;
    shadow.fps = tr.fps;
    shadow.heapKb = tr.heapKb;
    shadow.cards[tr.cardIdx]!.loadPct = tr.nextLoadPct;
    shadow.cards[tr.cardIdx]!.online = tr.nextOnline;
    batch(() => {
      setTicks(tr.ticks);
      setHighContrast(tr.highContrast);
      setPowerMode(tr.powerMode);
      setFps(tr.fps);
      setHeapKb(tr.heapKb);
      const cs = cardSigs[tr.cardIdx]!;
      cs.setLoadPct(tr.nextLoadPct);
      cs.setOnline(tr.nextOnline);
    });
  }
  printBenchChecksum();
  dispose();
}

function runStats(frames: number): void {
  const init = initialStatsState();
  const [ticks, setTicks] = createSignal(init.ticks);
  const [alerts, setAlerts] = createSignal(init.alerts);
  const [peak, setPeak] = createSignal(init.peak);

  const chanSigs = init.channels.map((ch) => {
    const [sample, setSample] = createSignal(ch.sample);
    const [hot, setHot] = createSignal(ch.hot);
    return { id: ch.id, sample, setSample, hot, setHot };
  });
  const [channels] = createSignal(chanSigs);

  const dispose = render(
    () => (
      <view class="w-full h-full p-3 flex-col gap-2 bg-slate-950">
        <view class="flex-row items-center justify-between">
          <text class="text-base font-bold text-white">{`Telemetry T${ticks()}`}</text>
          <text class={cx("text-xs font-bold", alerts() > 0 ? "text-amber-400" : "text-emerald-400")}>
            {`Alerts:${alerts()} Peak:${peak()}`}
          </text>
        </view>
        <view class="flex-col gap-1">
          <For each={channels()}>
            {(ch) => (
              <view class={cx("px-2 py-1 rounded flex-row items-center justify-between", ch.hot() ? "bg-amber-900" : "bg-slate-900")}>
                <text class="text-xs text-slate-300">{`CH-${ch.id}`}</text>
                <text class="text-xs font-bold text-white">{`${ch.sample()}mV`}</text>
              </view>
            )}
          </For>
        </view>
      </view>
    ),
    rootMirror,
  );

  let shadow = init;
  for (let f = 1; f <= frames; f++) {
    const tr = nextStatsTransition(shadow);
    shadow.ticks = tr.ticks;
    shadow.alerts = tr.nextAlerts;
    shadow.peak = tr.nextPeak;
    shadow.channels[tr.channelIdx]!.sample = tr.nextSample;
    shadow.channels[tr.channelIdx]!.hot = tr.nextHot;
    batch(() => {
      setTicks(tr.ticks);
      setAlerts(tr.nextAlerts);
      setPeak(tr.nextPeak);
      const cs = chanSigs[tr.channelIdx]!;
      cs.setSample(tr.nextSample);
      cs.setHot(tr.nextHot);
    });
  }
  printBenchChecksum();
  dispose();
}

function runMusic(frames: number): void {
  const init = initialMusicState();
  const [playing, setPlaying] = createSignal(init.playing);
  const [elapsedSec, setElapsedSec] = createSignal(init.elapsedSec);
  const [activeTrackId, setActiveTrackId] = createSignal(init.activeTrackId);
  const [volume, setVolume] = createSignal(init.volume);

  const trackSigs = init.tracks.map((tr) => {
    const [liked, setLiked] = createSignal(tr.liked);
    return { id: tr.id, title: tr.title, liked, setLiked };
  });
  const [tracks] = createSignal(trackSigs);

  const dispose = render(
    () => (
      <view class="w-full h-full p-4 flex-col gap-2 bg-slate-950">
        <view class="flex-row items-center justify-between">
          <text class="text-base font-bold text-emerald-400">
            {playing() ? `PLAY ${elapsedSec()}s` : `PAUSE ${elapsedSec()}s`}
          </text>
          <text class="text-xs text-slate-400">{`Track #${activeTrackId()} · Vol ${volume()}`}</text>
        </view>
        <view class="flex-col gap-1">
          <For each={tracks()}>
            {(tr) => (
              <view
                class={cx(
                  "px-3 py-1.5 rounded flex-row items-center justify-between",
                  tr.id === activeTrackId() ? "bg-emerald-900" : "bg-slate-900",
                )}
              >
                <text class="text-xs font-bold text-white">{`${tr.id}. ${tr.title}`}</text>
                <text class={cx("text-xs", tr.liked() ? "text-amber-400" : "text-slate-400")}>
                  {tr.liked() ? "LIKED" : "NONE"}
                </text>
              </view>
            )}
          </For>
        </view>
      </view>
    ),
    rootMirror,
  );

  let shadow = init;
  for (let f = 1; f <= frames; f++) {
    const tr = nextMusicTransition(shadow);
    shadow.ticks = tr.ticks;
    shadow.playing = tr.playing;
    shadow.elapsedSec = tr.elapsedSec;
    shadow.activeTrackId = tr.activeTrackId;
    shadow.volume = tr.volume;
    if (tr.toggledTrackIdx >= 0) {
      shadow.tracks[tr.toggledTrackIdx]!.liked = !shadow.tracks[tr.toggledTrackIdx]!.liked;
    }
    batch(() => {
      setPlaying(tr.playing);
      setElapsedSec(tr.elapsedSec);
      setActiveTrackId(tr.activeTrackId);
      setVolume(tr.volume);
      if (tr.toggledTrackIdx >= 0) {
        const ts = trackSigs[tr.toggledTrackIdx]!;
        ts.setLiked((v) => !v);
      }
    });
  }
  printBenchChecksum();
  dispose();
}

interface SolidOpRow {
  id: number;
  score: () => number;
  setScore: (n: number) => void;
}

function makeSolidRows(startId: number, count: number): SolidOpRow[] {
  return makeRowsRange(startId, count).map((r) => {
    const [score, setScore] = createSignal(r.score);
    return { id: r.id, score, setScore };
  });
}

function runOp(op: string, rounds: number): void {
  const initialCount =
    op === "create-100" || op === "create-1000"
      ? 0
      : op === "remove-row"
        ? 100 + rounds
        : 100;
  let nextId = initialCount + 1;
  const [rows, setRows] = createSignal<SolidOpRow[]>(makeSolidRows(1, initialCount));
  const [selectedId, setSelectedId] = createSignal(0);

  const dispose = render(
    () => (
      <view class="w-full h-full p-2 flex-col gap-1 bg-slate-950">
        <text class="text-xs font-bold text-slate-400">{`Rows:${rows().length} Sel:${selectedId()}`}</text>
        <view class="flex-col gap-0.5">
          <For each={rows()}>
            {(r) => (
              <view
                class={cx(
                  "px-2 py-1 rounded flex-row items-center justify-between",
                  r.id === selectedId() ? "bg-blue-800" : "bg-slate-900",
                )}
              >
                <text class="text-xs text-white">{`R${r.id}:${r.score()}`}</text>
              </view>
            )}
          </For>
        </view>
      </view>
    ),
    rootMirror,
  );

  if (op === "create-100" || op === "create-1000") {
    const n = op === "create-1000" ? 1000 : 100;
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        batch(() => {
          setRows([]);
          setSelectedId(0);
        });
      }
      const batchRows = makeSolidRows(nextId, n);
      nextId += n;
      setRows(batchRows);
    }
  } else if (op === "replace-all") {
    for (let r = 1; r <= rounds; r++) {
      const batchRows = makeSolidRows(nextId, 100);
      nextId += 100;
      setRows(batchRows);
    }
  } else if (op === "update-10th") {
    for (let r = 1; r <= rounds; r++) {
      const cur = rows();
      batch(() => {
        for (let i = 0; i < cur.length; i += 10) {
          const item = cur[i]!;
          item.setScore(item.score() + 7);
        }
      });
    }
  } else if (op === "select-row") {
    for (let r = 1; r <= rounds; r++) {
      const cur = rows();
      const target = cur[(r * 17) % cur.length]!;
      setSelectedId(target.id);
    }
  } else if (op === "swap-rows") {
    for (let r = 1; r <= rounds; r++) {
      const cur = rows().slice();
      const tmp = cur[1]!;
      cur[1] = cur[98]!;
      cur[98] = tmp;
      setRows(cur);
    }
  } else if (op === "remove-row") {
    for (let r = 1; r <= rounds; r++) {
      const cur = rows();
      const idx = (r * 7) % cur.length;
      const next = cur.slice(0, idx).concat(cur.slice(idx + 1));
      setRows(next);
    }
  } else if (op === "append-100") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        setRows(rows().slice(0, 100));
      }
      const extra = makeSolidRows(nextId, 100);
      nextId += 100;
      setRows(rows().concat(extra));
    }
  } else if (op === "clear-rows") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        const batchRows = makeSolidRows(nextId, 100);
        nextId += 100;
        setRows(batchRows);
      }
      batch(() => {
        setRows([]);
        setSelectedId(0);
      });
    }
  }

  printBenchChecksum();
  dispose();
}

globalThis.__runControlWorkload = (workload: string, iterations: number) => {
  resetMirrorTree();
  if (workload === "cold-hero") runHero(0);
  else if (workload === "hero") runHero(iterations);
  else if (workload === "stats") runStats(iterations);
  else if (workload === "music") runMusic(iterations);
  else runOp(workload, iterations);
};
