// Stopwatch App — centisecond timer, virtualized lap scroll, spring buttons & physical key bindings.

import { GestureEvent, Image, Show, Text, View, tw } from "../../src/index";
import { mapleDigitCp } from "./components";
import { devUptimeMs } from "./device";
import { M48_CP_TO_IDX, M48_H, M48_L, M48_T, M48_TEX_L, M48_W } from "./glyphs";
import { localSpring } from "./motion";
import { PAD2, clamp, notifySwInvalidate } from "./state";

type SwStatus = "stopped" | "running" | "paused";

const MAX_LAPS: number = 128;
const ELAPSED_SLOTS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
const VISIBLE_LAP_ROWS = [0, 1, 2, 3, 4, 5, 6];

const leftBtnSpring = localSpring(0, { duration: 0.3, bounce: 0.5 });
const rightBtnSpring = localSpring(0, { duration: 0.3, bounce: 0.5 });

let swStatus: SwStatus = "stopped";
let swStartedAt: number = 0;
let swAccumMs: number = 0;
let swElapsedMs: number = 0;
let swLastCs: number = -1;
let swLapCount: number = 0;
let swLapScroll: number = 0;
let lapDragOrigin: number = 0;
const swGlyphs = new Int32Array(11);
const swLapTitle: string[] = [];
const swLapFormatted: string[] = [];

function syncElapsedGlyphs(ms: number): void {
  const totalCs = (ms / 10) | 0;
  if (totalCs === swLastCs) return;
  swLastCs = totalCs;
  const cs = totalCs % 100;
  const totalSec = (totalCs / 100) | 0;
  const secs = totalSec % 60;
  const totalMin = (totalSec / 60) | 0;
  const mins = totalMin % 60;
  const hrs = (totalMin / 60) | 0;
  swGlyphs[0] = M48_CP_TO_IDX[mapleDigitCp(((hrs / 10) | 0) % 10)];
  swGlyphs[1] = M48_CP_TO_IDX[mapleDigitCp(hrs % 10)];
  swGlyphs[2] = M48_CP_TO_IDX[58];
  swGlyphs[3] = M48_CP_TO_IDX[mapleDigitCp((mins / 10) | 0)];
  swGlyphs[4] = M48_CP_TO_IDX[mapleDigitCp(mins % 10)];
  swGlyphs[5] = M48_CP_TO_IDX[58];
  swGlyphs[6] = M48_CP_TO_IDX[mapleDigitCp((secs / 10) | 0)];
  swGlyphs[7] = M48_CP_TO_IDX[mapleDigitCp(secs % 10)];
  swGlyphs[8] = M48_CP_TO_IDX[46];
  swGlyphs[9] = M48_CP_TO_IDX[mapleDigitCp((cs / 10) | 0)];
  swGlyphs[10] = M48_CP_TO_IDX[mapleDigitCp(cs % 10)];
}
syncElapsedGlyphs(0);

export function resetStopwatch(): void {
  swStatus = "stopped";
  swAccumMs = 0;
  swElapsedMs = 0;
  swLapCount = 0;
  swLapScroll = 0;
  syncElapsedGlyphs(0);
}

function readElapsedNow(): number {
  return swStatus === "running" ? ((swAccumMs + devUptimeMs - swStartedAt) | 0) : (swAccumMs | 0);
}

function formatLapTime(lms: number): string {
  const lh = (lms / 3600000) | 0;
  const lm = ((lms / 60000) | 0) % 60;
  const ls = ((lms / 1000) | 0) % 60;
  const lc = ((lms % 1000) / 10) | 0;
  return `${PAD2[lh % 100]}:${PAD2[lm]}:${PAD2[ls]}.${PAD2[lc]}`;
}

function handleSwLeft(): void {
  if (swStatus === "running") {
    if (swLapCount < MAX_LAPS) {
      const idx = swLapCount;
      swLapTitle[idx] = `LAP ${idx + 1}`;
      swLapFormatted[idx] = formatLapTime(readElapsedNow());
      swLapCount = idx + 1;
    }
  } else if (swStatus === "paused") {
    resetStopwatch();
  }
  notifySwInvalidate();
}

function handleSwRight(): void {
  if (swStatus === "running") {
    swAccumMs = swAccumMs + devUptimeMs - swStartedAt;
    swElapsedMs = swAccumMs | 0;
    syncElapsedGlyphs(swElapsedMs);
    swStatus = "paused";
  } else {
    swStartedAt = devUptimeMs;
    swStatus = "running";
  }
  notifySwInvalidate();
}

function handleLapPan(ev: GestureEvent): void {
  if (ev.phase === "start") {
    lapDragOrigin = swLapScroll;
  } else if (ev.phase === "move") {
    const content = swLapCount * 48 + 98;
    const lim = content > 214 ? content - 214 : 0;
    swLapScroll = clamp(lapDragOrigin - ev.dy, 0, lim);
    notifySwInvalidate();
  }
}

export function isStopwatchRunning(): boolean {
  return swStatus === "running";
}

export function enterStopwatchPage(): void {
  swLapScroll = 0;
  leftBtnSpring.snap(0);
  rightBtnSpring.snap(0);
  syncElapsedGlyphs(swElapsedMs);
}

export function stepStopwatchTimerFrame(): void {
  if (swStatus === "running") {
    swElapsedMs = readElapsedNow();
    syncElapsedGlyphs(swElapsedMs);
  }
}

export function stopwatchKeyADown(): void {
  handleSwLeft();
  leftBtnSpring.to(8);
}

export function stopwatchKeyAUp(): void {
  leftBtnSpring.to(0);
}

export function stopwatchKeyBDown(): void {
  handleSwRight();
  rightBtnSpring.to(8);
}

export function stopwatchKeyBUp(): void {
  rightBtnSpring.to(0);
}

export function StopwatchPage() {
  const running = swStatus === "running";
  const leftOff = Math.round(leftBtnSpring.value);
  const rightOff = Math.round(rightBtnSpring.value);

  return (
    <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
      <View
        class="absolute left-[109] top-[54] w-[105] h-[72] rounded-[34] bg-[#b3cdff] contain-strict"
        style={{ translateX: leftOff, translateY: leftOff }}
        onPress={handleSwLeft}
      >
        <View class="absolute left-0 top-[20] w-[105] h-[32] flex items-center justify-center contain-strict">
          <Text class="w-[105] h-[32] text-2xl text-[#2e487a] text-center">
            {swStatus === "paused" ? "RESET" : "LAP"}
          </Text>
        </View>
      </View>

      <View
        class={tw(
          "absolute left-[253] top-[54] w-[105] h-[72] rounded-[34] contain-strict",
          running ? "bg-[#ff9eab]" : "bg-[#9cf1b6]"
        )}
        style={{ translateX: -rightOff, translateY: rightOff }}
        onPress={handleSwRight}
      >
        <View class="absolute left-0 top-[20] w-[105] h-[32] flex items-center justify-center contain-strict">
          <Text
            class={tw(
              "w-[105] h-[32] text-2xl text-center",
              running ? "text-[#7a1926]" : "text-[#176c31]"
            )}
          >
            {running ? "STOP" : "START"}
          </Text>
        </View>
      </View>

      <View class="absolute left-0 top-[148] w-[466] h-[330] rounded-[60] bg-[#41484b] contain-strict">
        <View class="absolute left-0 top-[26] w-[466] h-[55] contain-strict">
          {ELAPSED_SLOTS.map((slot) => {
            const gi = swGlyphs[slot];
            return (
              <View class="absolute top-0 w-[36] h-[55]" style={{ left: 74 + slot * 29 }}>
                <Image
                  class="absolute"
                  left={M48_L[gi]}
                  top={M48_T[gi]}
                  width={M48_W[gi]}
                  height={M48_H[gi]}
                  handle={M48_TEX_L[gi]}
                />
              </View>
            );
          })}
        </View>

        <View class="absolute left-[153] top-[98] w-[160] h-[4] rounded-[2] bg-[#58646a]" />

        <View
          class="absolute left-0 top-[104] w-[466] h-[214] rounded-[60] bg-[#41484b] overflow-hidden contain-strict"
          onPan={handleLapPan}
        >
          <Show when={swLapCount === 0} keepAlive={true}>
            <View class="absolute left-0 top-[42] w-[466] h-[33] flex items-center justify-center contain-strict" hitPass={1}>
              <Text class="w-[466] h-[33] text-2xl text-[#b3cdff] text-center" hitPass={1}>
                -.-
              </Text>
            </View>
          </Show>

          <View class="absolute left-0 top-[24] w-[466] h-[1200]" style={{ translateY: -swLapScroll }} hitPass={1}>
            {VISIBLE_LAP_ROWS.map((rowOff) => {
              const firstLap =
                swLapScroll > 58
                  ? Math.min(((swLapScroll - 58) / 48) | 0, Math.max(0, swLapCount - 1))
                  : 0;
              const line = firstLap + rowOff;
              const vis = line < swLapCount;
              const lapIdx = swLapCount - 1 - line;
              return (
                <View
                  class="absolute left-0 top-0 w-[466] h-[34] contain-strict"
                  visible={vis}
                  style={{ translateY: line * 48 }}
                  hitPass={1}
                >
                  <View class="absolute left-[64] top-0 w-[120] h-[34] contain-strict" hitPass={1}>
                    <Text class="w-[120] h-[34] text-xl text-[#b3cdff] text-left" hitPass={1}>
                      {vis ? swLapTitle[lapIdx] : ""}
                    </Text>
                  </View>
                  <View class="absolute left-[215] top-0 w-[187] h-[34] contain-strict" hitPass={1}>
                    <Text class="w-[187] h-[34] text-xl text-[#b3cdff] text-right" hitPass={1}>
                      {vis ? swLapFormatted[lapIdx] : ""}
                    </Text>
                  </View>
                </View>
              );
            })}
          </View>
        </View>
      </View>
    </View>
  );
}
