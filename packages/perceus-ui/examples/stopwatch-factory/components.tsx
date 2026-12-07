// Reusable TSX UI widgets for StopWatch Factory:
// - `<TopClock />` curved bezel clock (Launcher & Stopwatch)
// - `<WheelRoller />` multi-instance physics drum-roller with `onPan` + `tween`

import { GestureEvent, Image, Text, View, tw } from "../../src/index";
import { devHour, devMinute } from "./device";
import { M28_CP_TO_IDX, M28_H, M28_L, M28_T, M28_TEX_C, M28_TEX_W, M28_W } from "./glyphs";
import { LocalTween, localTween } from "./motion";
import { PAD2, clamp, notifySwInvalidate, page } from "./state";

interface TopClockSlot {
  left: number;
  top: number;
  rot: number;
}

const TOP_CLOCK_SLOTS: TopClockSlot[] = [
  { left: 188, top: 7, rot: -10 },
  { left: 209, top: 5, rot: -4.6 },
  { left: 224, top: 3, rot: 0 },
  { left: 239, top: 5, rot: 3.2 },
  { left: 259, top: 8, rot: 8.4 },
];

export function mapleDigitCp(d: number): number {
  return d === 0 ? 79 : 48 + d;
}

export function hmGlyphIdx(slot: number, hour: number, minute: number): number {
  const cp =
    slot === 0
      ? mapleDigitCp((hour / 10) | 0)
      : slot === 1
        ? mapleDigitCp(hour % 10)
        : slot === 2
          ? 58
          : slot === 3
            ? mapleDigitCp((minute / 10) | 0)
            : mapleDigitCp(minute % 10);
  return cp >= 0 && cp < 128 ? M28_CP_TO_IDX[cp] : -1;
}

export function TopClock() {
  return (
    <View class="absolute left-0 top-0 w-[466] h-[60] z-20 contain-strict" hitPass={1}>
      {TOP_CLOCK_SLOTS.map((slot, idx) => {
        const gi = hmGlyphIdx(idx, devHour, devMinute);
        const texTbl = page === "stopwatch" ? M28_TEX_C : M28_TEX_W;
        return (
          <View class="absolute w-[20] h-[34]" left={slot.left} top={slot.top} rotate={slot.rot} hitPass={1}>
            <View class="absolute left-[1] top-0 w-[20] h-[33]" hitPass={1}>
              <Image
                class="absolute"
                hitPass={1}
                visible={gi >= 0}
                left={gi >= 0 ? M28_L[gi] : 0}
                top={gi >= 0 ? M28_T[gi] : 0}
                width={gi >= 0 ? M28_W[gi] : 1}
                height={gi >= 0 ? M28_H[gi] : 1}
                handle={gi >= 0 ? texTbl[gi] : -1}
              />
            </View>
          </View>
        );
      })}
    </View>
  );
}

// ---------------------------------------------------------------------------
// Multi-instance `<WheelRoller />` widget (`onPan` + `tween(..., "lvOut")`)
// ---------------------------------------------------------------------------
const ROLLER_ROW_PX: number = 46;
const ROLLER_OFFSETS = [-2, -1, 0, 1, 2];

export interface RollerModel {
  count: number;
  wrap: boolean;
  offsetBase: number;
  pad2: boolean;
  pos: LocalTween;
  dragStart: number;
  moved: boolean;
  onPan: (ev: GestureEvent) => void;
  reset: (count: number, wrap: boolean, initial: number) => void;
  value: () => number;
  rowAt: (relOffset: number) => number;
  formatRow: (relOffset: number) => string;
}

export function createRoller(
  count: number,
  wrap: boolean,
  initial: number,
  offsetBase: number = 0,
  pad2: boolean = true
): RollerModel {
  const pos = localTween(initial, 240, "lvOut");
  const model: RollerModel = {
    count: count,
    wrap: wrap,
    offsetBase: offsetBase,
    pad2: pad2,
    pos: pos,
    dragStart: initial,
    moved: false,
    onPan(ev: GestureEvent): void {
      handleRollerPan(model, ev);
    },
    reset(nextCount: number, nextWrap: boolean, nextInitial: number): void {
      model.count = nextCount;
      model.wrap = nextWrap;
      pos.snap(nextInitial);
    },
    value(): number {
      const n = model.count;
      if (n <= 0) return 0;
      const v = Math.round(pos.value);
      return model.wrap ? ((v % n) + n) % n : clamp(v, 0, n - 1);
    },
    rowAt(relOffset: number): number {
      const n = model.count;
      if (n <= 0) return -1;
      const v = Math.round(pos.value) + relOffset;
      if (model.wrap) return ((v % n) + n) % n;
      return v >= 0 && v < n ? v : -1;
    },
    formatRow(relOffset: number): string {
      const idx = model.rowAt(relOffset);
      if (idx < 0) return "";
      const num = idx + model.offsetBase;
      if (model.pad2 && num >= 0 && num < 100) {
        return PAD2[num];
      }
      return "" + num;
    },
  };
  return model;
}

function handleRollerPan(r: RollerModel, ev: GestureEvent): void {
  if (ev.phase === "start") {
    r.dragStart = r.pos.value;
    r.moved = false;
  } else if (ev.phase === "move") {
    if (ev.dy > 6 || ev.dy < -6) {
      r.moved = true;
      let next = r.dragStart - ev.dy / ROLLER_ROW_PX;
      if (!r.wrap) {
        next = clamp(next, -0.4, r.count - 1 + 0.4);
      }
      r.pos.snap(next);
      notifySwInvalidate();
    }
  } else if (ev.phase === "end") {
    if (r.moved) {
      const glide = (-ev.vy * 33.0 * 9.0) / ROLLER_ROW_PX;
      let to = Math.round(r.pos.value + glide);
      if (!r.wrap) to = clamp(to, 0, r.count - 1);
      r.pos.to(to);
      notifySwInvalidate();
    } else {
      const step = Math.round((ev.localY - 82) / ROLLER_ROW_PX);
      if (step !== 0) {
        let to = Math.round(r.pos.value) + step;
        if (!r.wrap) to = clamp(to, 0, r.count - 1);
        r.pos.to(to);
        notifySwInvalidate();
      }
    }
  }
}

export interface WheelRollerProps {
  roller: RollerModel;
  left: number;
  top: number;
  width: number;
}

export function WheelRoller(p: WheelRollerProps) {
  const r = p.roller;
  const shiftPx = Math.round((Math.round(r.pos.value) - r.pos.value) * ROLLER_ROW_PX);
  return (
    <View
      class="absolute h-[164] rounded-[24] bg-[#2a2a2a] overflow-hidden contain-strict"
      style={{ left: p.left, top: p.top, width: p.width }}
      hitRect={{ x: p.left, y: p.top, w: p.width, h: 164 }}
      onPan={r.onPan}
    >
      <View class="absolute left-0 top-[59] h-[46] bg-[#3f3f3f]" style={{ width: p.width }} hitPass={1} />
      <View
        class="absolute left-0 top-0 h-[164]"
        style={{ width: p.width, translateY: shiftPx }}
        hitPass={1}
      >
        {ROLLER_OFFSETS.map((rel, i) => (
          <View
            class="absolute left-0 h-[46] flex items-center justify-center"
            style={{ top: -33 + i * ROLLER_ROW_PX, width: p.width }}
            hitPass={1}
          >
            <Text
              class={tw(
                "h-[46] text-center",
                rel === 0 ? "text-4xl text-[#ffffff]" : "text-2xl text-[#8e8e8e]"
              )}
              style={{ width: p.width }}
              hitPass={1}
            >
              {r.formatRow(rel)}
            </Text>
          </View>
        ))}
      </View>
    </View>
  );
}
