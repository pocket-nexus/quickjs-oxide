import { flushSync, mount, unmount } from "svelte";
import svelteRenderer from "./renderer";
import HeroApp from "./HeroApp.svelte";
import StatsApp from "./StatsApp.svelte";
import MusicApp from "./MusicApp.svelte";
import OpsApp from "./OpsApp.svelte";
import {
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

function mountSvelte(Comp: any, stateObj: Record<string, any>): any {
  const inst = mount(Comp, {
    target: rootMirror as unknown as Element,
    props: { m: stateObj },
    renderer: svelteRenderer,
  } as any);
  flushSync();
  return inst;
}

function runHero(frames: number): void {
  const m = $state(initialHeroState());
  const inst = mountSvelte(HeroApp, m);
  for (let f = 1; f <= frames; f++) {
    const tr = nextHeroTransition(m);
    m.ticks = tr.ticks;
    m.highContrast = tr.highContrast;
    m.powerMode = tr.powerMode;
    m.fps = tr.fps;
    m.heapKb = tr.heapKb;
    m.cards[tr.cardIdx]!.loadPct = tr.nextLoadPct;
    m.cards[tr.cardIdx]!.online = tr.nextOnline;
    flushSync();
  }
  printBenchChecksum();
  unmount(inst);
}

function runStats(frames: number): void {
  const m = $state(initialStatsState());
  const inst = mountSvelte(StatsApp, m);
  for (let f = 1; f <= frames; f++) {
    const tr = nextStatsTransition(m);
    m.ticks = tr.ticks;
    m.alerts = tr.nextAlerts;
    m.peak = tr.nextPeak;
    m.channels[tr.channelIdx]!.sample = tr.nextSample;
    m.channels[tr.channelIdx]!.hot = tr.nextHot;
    flushSync();
  }
  printBenchChecksum();
  unmount(inst);
}

function runMusic(frames: number): void {
  const m = $state(initialMusicState());
  const inst = mountSvelte(MusicApp, m);
  for (let f = 1; f <= frames; f++) {
    const tr = nextMusicTransition(m);
    m.ticks = tr.ticks;
    m.playing = tr.playing;
    m.elapsedSec = tr.elapsedSec;
    m.activeTrackId = tr.activeTrackId;
    m.volume = tr.volume;
    if (tr.toggledTrackIdx >= 0) {
      const item = m.tracks[tr.toggledTrackIdx]!;
      item.liked = !item.liked;
    }
    flushSync();
  }
  printBenchChecksum();
  unmount(inst);
}

function runOp(op: string, rounds: number): void {
  const initialCount =
    op === "create-100" || op === "create-1000"
      ? 0
      : op === "remove-row"
        ? 100 + rounds
        : 100;
  let nextId = initialCount + 1;
  const m = $state({
    selectedId: 0,
    rows: makeRowsRange(1, initialCount),
  });
  const inst = mountSvelte(OpsApp, m);

  if (op === "create-100" || op === "create-1000") {
    const n = op === "create-1000" ? 1000 : 100;
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        m.rows = [];
        m.selectedId = 0;
        flushSync();
      }
      m.rows = makeRowsRange(nextId, n);
      nextId += n;
      flushSync();
    }
  } else if (op === "replace-all") {
    for (let r = 1; r <= rounds; r++) {
      m.rows = makeRowsRange(nextId, 100);
      nextId += 100;
      flushSync();
    }
  } else if (op === "update-10th") {
    for (let r = 1; r <= rounds; r++) {
      for (let i = 0; i < m.rows.length; i += 10) {
        m.rows[i]!.score += 7;
      }
      flushSync();
    }
  } else if (op === "select-row") {
    for (let r = 1; r <= rounds; r++) {
      m.selectedId = m.rows[(r * 17) % m.rows.length]!.id;
      flushSync();
    }
  } else if (op === "swap-rows") {
    for (let r = 1; r <= rounds; r++) {
      const tmp = m.rows[1]!;
      m.rows[1] = m.rows[98]!;
      m.rows[98] = tmp;
      flushSync();
    }
  } else if (op === "remove-row") {
    for (let r = 1; r <= rounds; r++) {
      const idx = (r * 7) % m.rows.length;
      m.rows.splice(idx, 1);
      flushSync();
    }
  } else if (op === "append-100") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        m.rows.splice(100);
        flushSync();
      }
      const extra = makeRowsRange(nextId, 100);
      nextId += 100;
      m.rows.push(...extra);
      flushSync();
    }
  } else if (op === "clear-rows") {
    for (let r = 1; r <= rounds; r++) {
      if (r > 1) {
        m.rows = makeRowsRange(nextId, 100);
        nextId += 100;
        flushSync();
      }
      m.rows = [];
      m.selectedId = 0;
      flushSync();
    }
  }

  printBenchChecksum();
  unmount(inst);
}

globalThis.__runControlWorkload = (workload: string, iterations: number) => {
  resetMirrorTree();
  if (workload === "cold-hero") runHero(0);
  else if (workload === "hero") runHero(iterations);
  else if (workload === "stats") runStats(iterations);
  else if (workload === "music") runMusic(iterations);
  else runOp(workload, iterations);
};
