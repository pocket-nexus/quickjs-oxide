// WatchFace App — 4 Faces (Classic, Flow, BigNum, Simple) in Perceus-UI TSX + Tailwind.

import {
  GestureEvent,
  Image,
  Match,
  Show,
  Switch,
  Text,
  View,
  tw,
  twVariants,
} from "../../src/index";
import { hmGlyphIdx } from "./components";
import { devAccelX, devAccelY, devDay, devHour, devMinute, devSecond, devWeekday } from "./device";
import {
  BN_TEX,
  C108_CP_TO_IDX,
  C108_H0,
  C108_L,
  C108_T0,
  C108_T1,
  C108_TEX0,
  C108_TEX1,
  C108_W0,
  C64_DIGIT_L,
  C64_DIGIT_W,
  C64_ROW_ORDER,
  C64_ROW_TOP,
  C64_TEX,
  M28_H,
  M28_L,
  M28_T,
  M28_TEX_D,
  M28_W,
  TEX_HAND_HOUR,
  TEX_HAND_MIN,
  TEX_HAND_SEC,
} from "./glyphs";
import { LocalSpring, localSpring } from "./motion";
import { WEEKDAYS, fmtDateLine, notifySwInvalidate } from "./state";

const FLOW_BG_CLS = twVariants([
  "bg-[#000000]",
  "bg-[#eeeeee]",
  "bg-[#c2efeb]",
  "bg-[#eee0cb]",
  "bg-[#b1cc74]",
  "bg-[#8a89c0]",
  "bg-[#f26419]",
  "bg-[#f2d7ee]",
  "bg-[#048a81]",
  "bg-[#9db4c0]",
]);

const FLOW_PANEL_CLS = twVariants([
  "bg-[#1a1919]",
  "bg-[#e4e3e3]",
  "bg-[#b1e1dd]",
  "bg-[#d9cab2]",
  "bg-[#a4bd6b]",
  "bg-[#8180b4]",
  "bg-[#f6722c]",
  "bg-[#e9c9e5]",
  "bg-[#05968c]",
  "bg-[#92a8b3]",
]);

const FLOW_DATE_CLS = twVariants([
  "text-[#a0a0a0]",
  "text-[#525252]",
  "text-[#6a938f]",
  "text-[#948063]",
  "text-[#668323]",
  "text-[#cbcbff]",
  "text-[#ffd3bc]",
  "text-[#a4789d]",
  "text-[#70cfc9]",
  "text-[#dcf3ff]",
]);

const FLOW_DOT_CLS = twVariants([
  "bg-[#a0a0a0]",
  "bg-[#525252]",
  "bg-[#6a938f]",
  "bg-[#948063]",
  "bg-[#668323]",
  "bg-[#cbcbff]",
  "bg-[#ffd3bc]",
  "bg-[#a4789d]",
  "bg-[#70cfc9]",
  "bg-[#dcf3ff]",
]);

interface TickMark {
  isHour: boolean;
  left: number;
  width: number;
  tx: number;
  ty: number;
  deg: number;
}

const DIAL_TICKS: TickMark[] = [];
for (let i = 0; i < 60; i = i + 1) {
  const isHour = i % 5 === 0;
  const len = isHour ? 28 : 14;
  const mid = 224.0 - len * 0.5;
  const deg = i * 6 - 90;
  const rad = deg * 0.017453292519943295;
  DIAL_TICKS.push({
    isHour,
    left: isHour ? 219 : 226,
    width: len,
    tx: Math.round(mid * Math.cos(rad)),
    ty: Math.round(mid * Math.sin(rad)),
    deg,
  });
}

interface FlowDigitRow {
  dig: number;
  left: number;
  top: number;
  width: number;
}

const FLOW_DIGITS: FlowDigitRow[] = [];
for (let r = 0; r < 12; r = r + 1) {
  const dig = C64_ROW_ORDER[r];
  FLOW_DIGITS.push({
    dig,
    left: C64_DIGIT_L[dig],
    top: C64_ROW_TOP[r],
    width: C64_DIGIT_W[dig],
  });
}

const CLASSIC_HM_SLOTS = [0, 1, 2, 3, 4];
const SIMPLE_LEFT_PX = [80, 144, 208, 272, 336];
const ANCHOR_X = [-117, 0, 117];
const ANCHOR_Y = [-22, -22, -22];

const flowSprings: LocalSpring[] = [
  localSpring(66, { duration: 0.6, bounce: 0.05 }),
  localSpring(66, { duration: 0.6, bounce: 0.05 }),
  localSpring(66, { duration: 0.6, bounce: 0.05 }),
  localSpring(66, { duration: 0.6, bounce: 0.05 }),
  localSpring(66, { duration: 0.6, bounce: 0.05 }),
  localSpring(66, { duration: 0.6, bounce: 0.05 }),
];
const secondDotSpring = localSpring(0, { duration: 0.3, bounce: 0.4 });

const flowIdx = new Int32Array(6).fill(1);
const flowLastVal = new Int32Array(3);
const anchorDX = new Int32Array(3);
const anchorDY = new Int32Array(3);

let watchFace: number = 0;
let classicMode: number = 0;
let flowTheme: number = 0;
let bigPalette: number = 0;
let simpleTheme: number = 0;
let simpleDot: boolean = true;
let simpleTips: boolean = true;
let lastDotAngle: number = 0;

let watchRot: number = 0;
let filtX: number = 0;
let filtY: number = -1;
let turning: boolean = false;
let swipeStartRot: number = 0;

function updateFlowNumber(pairIdx: number, val: number, animate: boolean): void {
  const inc = flowLastVal[pairIdx] < val;
  for (let d = 0; d < 2; d = d + 1) {
    const slot = pairIdx * 2 + d;
    const digit = d === 0 ? ((val / 10) | 0) : val % 10;
    const sp = flowSprings[slot];
    if (!animate) {
      flowIdx[slot] = digit + 1;
      sp.snap(flowIdx[slot] * 66.0);
      continue;
    }
    let guard = 0;
    while (flowIdx[slot] - 1 !== digit && guard < 12) {
      guard = guard + 1;
      if (inc) {
        if (flowIdx[slot] >= 10) {
          flowIdx[slot] = 1;
          sp.value = sp.value - 660.0;
        } else {
          flowIdx[slot] = flowIdx[slot] + 1;
        }
      } else if (flowIdx[slot] <= 1) {
        flowIdx[slot] = 10;
        sp.value = sp.value + 660.0;
      } else {
        flowIdx[slot] = flowIdx[slot] - 1;
      }
    }
    sp.to(flowIdx[slot] * 66.0);
  }
  flowLastVal[pairIdx] = val;
}

function updateFlowAnchors(): void {
  const r = watchRot * 0.017453292519943295;
  const c = Math.cos(r);
  const sn = Math.sin(r);
  for (let k = 0; k < 3; k = k + 1) {
    const ax = ANCHOR_X[k];
    const ay = ANCHOR_Y[k];
    anchorDX[k] = Math.round(c * ax - sn * ay - ax);
    anchorDY[k] = Math.round(sn * ax + c * ay - ay);
  }
}

function resetActiveFace(): void {
  classicMode = 0;
  flowTheme = 0;
  bigPalette = 0;
  simpleTheme = 0;
  simpleDot = true;
  simpleTips = true;
  lastDotAngle = 0;
  updateFlowNumber(0, devHour, false);
  updateFlowNumber(1, devMinute, false);
  updateFlowNumber(2, devSecond, false);
  secondDotSpring.snap(0);
  updateFlowAnchors();
  notifySwInvalidate();
}

export function switchWatchFace(delta: number): void {
  watchFace = (watchFace + delta + 4) & 3;
  resetActiveFace();
}

function updateWristRotation(): void {
  const x = devAccelX;
  const y = devAccelY;
  const mag = Math.sqrt(x * x + y * y);
  if (mag < 0.3) return;
  filtX = filtX + (x / mag - filtX) * 0.5;
  filtY = filtY + (y / mag - filtY) * 0.5;
  const target = Math.atan2(filtX, -filtY) * 57.29578;
  let delta = target - watchRot;
  while (delta > 180) delta = delta - 360;
  while (delta < -180) delta = delta + 360;
  const err = delta < 0 ? -delta : delta;
  if (turning) {
    if (err < 1.0) {
      turning = false;
      return;
    }
  } else if (err < 3.0) {
    return;
  } else {
    turning = true;
  }
  watchRot = watchRot + delta;
  if (watchRot > 180) watchRot = watchRot - 360;
  if (watchRot < -180) watchRot = watchRot + 360;
  updateFlowAnchors();
  notifySwInvalidate();
}

function cycleWatchTheme(): void {
  if (watchFace === 0) classicMode = (classicMode + 1) % 3;
  else if (watchFace === 1) flowTheme = (flowTheme + 1) % 10;
  else if (watchFace === 2) bigPalette = (bigPalette + 1) & 3;
  else simpleTheme = (simpleTheme + 1) % 10;
  notifySwInvalidate();
}

function handleWatchPan(ev: GestureEvent): void {
  if (ev.phase === "start") {
    swipeStartRot = watchRot;
  } else if (ev.phase === "end") {
    const rad = swipeStartRot * 0.017453292519943295;
    const c = Math.cos(rad);
    const sn = Math.sin(rad);
    const rx = c * ev.dx + sn * ev.dy;
    const ry = -sn * ev.dx + c * ev.dy;
    const arx = rx < 0 ? -rx : rx;
    const ary = ry < 0 ? -ry : ry;
    if (arx >= 60 && arx > ary) {
      switchWatchFace(rx < 0 ? 1 : -1);
    }
  }
}

function fmtDayCode(day: number): string {
  const d10 = (day / 10) | 0;
  const d1 = day % 10;
  return (d10 === 0 ? "O" : "" + d10) + (d1 === 0 ? "O" : "" + d1);
}

function simpleGlyphIdx(slot: number, hour: number, minute: number): number {
  const cp =
    slot === 0
      ? 48 + ((hour / 10) | 0)
      : slot === 1
        ? 48 + (hour % 10)
        : slot === 2
          ? 58
          : slot === 3
            ? 48 + ((minute / 10) | 0)
            : 48 + (minute % 10);
  return C108_CP_TO_IDX[cp];
}

let lastWatchSec: number = -1;
let lastWatchImuKey: number = -999999;

export function currentWatchFace(): number {
  return watchFace;
}

export function hideWatchSimpleTips(): void {
  simpleTips = false;
}

export function isWatchSimpleTipsActive(): boolean {
  return watchFace === 3 && simpleTips;
}

export function enterWatchPage(): void {
  watchFace = 0;
  filtX = 0;
  filtY = -1;
  turning = false;
  watchRot = 0;
  lastWatchSec = devSecond;
  lastWatchImuKey = Math.round(devAccelX * 25) * 1024 + Math.round(devAccelY * 25);
  resetActiveFace();
}

export function stepWatchPageFrame(): void {
  if (devSecond !== lastWatchSec) {
    lastWatchSec = devSecond;
    if (watchFace === 1) {
      updateFlowNumber(0, devHour, true);
      updateFlowNumber(1, devMinute, true);
      updateFlowNumber(2, devSecond, true);
    } else if (watchFace === 3) {
      const tgt = devSecond * 6;
      let d = tgt - lastDotAngle;
      if (secondDotSpring.value !== 0 || lastDotAngle !== 0) {
        while (d > 180) d = d - 360;
        while (d < -180) d = d + 360;
      }
      lastDotAngle = lastDotAngle + d;
      secondDotSpring.to(lastDotAngle);
    }
  }
  const imuKey = Math.round(devAccelX * 25) * 1024 + Math.round(devAccelY * 25);
  if (imuKey !== lastWatchImuKey) {
    lastWatchImuKey = imuKey;
    updateWristRotation();
  }
}

// ---------------------------------------------------------------------------
// Reusable multi-instance sub-components
// ---------------------------------------------------------------------------

interface FlowReelProps {
  left: number;
  slotIdx: number;
  theme: number;
}

function FlowDigitReel(p: FlowReelProps) {
  const th = p.theme;
  return (
    <View class="absolute top-[33] w-[50] h-[66] overflow-hidden" style={{ left: p.left }} hitPass={1}>
      <View
        class="absolute left-0 top-0 w-[50] h-[792]"
        style={{ translateY: -Math.round(flowSprings[p.slotIdx].value) }}
        hitPass={1}
      >
        {FLOW_DIGITS.map((d) => (
          <Image
            class="absolute h-[64]"
            left={d.left}
            top={d.top}
            width={d.width}
            handle={C64_TEX[th * 10 + d.dig]}
            hitPass={1}
          />
        ))}
      </View>
    </View>
  );
}

interface FlowPanelProps {
  left: number;
  pairIdx: number;
  theme: number;
}

function FlowPairPanel(p: FlowPanelProps) {
  return (
    <View
      class={tw("absolute top-[145] w-[100] h-[132] rounded-[42]", FLOW_PANEL_CLS[p.theme])}
      style={{
        left: p.left,
        translateX: anchorDX[p.pairIdx],
        translateY: anchorDY[p.pairIdx],
      }}
      hitPass={1}
    >
      <FlowDigitReel left={7} slotIdx={p.pairIdx * 2} theme={p.theme} />
      <FlowDigitReel left={43} slotIdx={p.pairIdx * 2 + 1} theme={p.theme} />
    </View>
  );
}

function WatchClassicFace() {
  const secDeg = devSecond * 6 - 90;
  const minDeg = (devMinute + devSecond / 60.0) * 6.0 - 90.0;
  const hrDeg = ((devHour % 12) + devMinute / 60.0 + devSecond / 3600.0) * 30.0 - 90.0;
  return (
    <View class="absolute inset-0 w-[466] h-[466]" style={{ rotate: watchRot }} hitPass={1}>
      <View class="absolute inset-0 w-[466] h-[466]" visible={classicMode < 2} hitPass={1}>
        {DIAL_TICKS.map((t) => (
          <View
            class={tw("absolute top-[232] h-[2]", t.isHour ? "bg-[#6e6e6e]" : "bg-[#454545]")}
            style={{ left: t.left, width: t.width, translateX: t.tx, translateY: t.ty, rotate: t.deg }}
            hitPass={1}
          />
        ))}
      </View>

      <View class="absolute inset-0 w-[466] h-[466]" visible={classicMode === 0} hitPass={1}>
        <View class="absolute left-0 top-[320] w-[466] h-[34]" hitPass={1}>
          {CLASSIC_HM_SLOTS.map((slotIdx) => {
            const gi = hmGlyphIdx(slotIdx, devHour, devMinute);
            return (
              <View class="absolute top-0 w-[20] h-[33]" style={{ left: 191 + slotIdx * 17 }} hitPass={1}>
                <Image
                  class="absolute"
                  visible={gi >= 0}
                  left={gi >= 0 ? M28_L[gi] : 0}
                  top={gi >= 0 ? M28_T[gi] : 0}
                  width={gi >= 0 ? M28_W[gi] : 1}
                  height={gi >= 0 ? M28_H[gi] : 1}
                  handle={gi >= 0 ? M28_TEX_D[gi] : -1}
                  hitPass={1}
                />
              </View>
            );
          })}
        </View>

        <View class="absolute left-0 top-[357] w-[466] h-[30] flex items-center justify-center contain-strict" hitPass={1}>
          <Text class="w-[466] h-[30] text-2xl text-[#717171] text-center" hitPass={1}>
            {WEEKDAYS[devWeekday % 7]}
          </Text>
        </View>
        <View class="absolute left-[334] top-[216] w-[48] h-[34] rounded-[17] bg-[#101010] contain-strict" hitPass={1}>
          <View class="absolute left-0 top-[2] w-[48] h-[30] flex items-center justify-center contain-strict" hitPass={1}>
            <Text class="w-[48] h-[30] text-2xl text-[#8b8b8b] text-center" hitPass={1}>
              {fmtDayCode(devDay)}
            </Text>
          </View>
        </View>
      </View>

      <View
        class="absolute left-[221] top-[226] w-[128] h-[16]"
        style={{ originX: -0.40625, originY: -0.0625, rotate: hrDeg }}
        hitPass={1}
      >
        <Image class="absolute left-0 top-0 w-[128] h-[16]" handle={TEX_HAND_HOUR} hitPass={1} />
      </View>
      <View
        class="absolute left-[214] top-[229] w-[256] h-[8]"
        style={{ originX: -0.42578, rotate: minDeg }}
        hitPass={1}
      >
        <Image class="absolute left-0 top-0 w-[256] h-[8]" handle={TEX_HAND_MIN} hitPass={1} />
      </View>
      <View
        class="absolute left-[204] top-[226] w-[256] h-[16]"
        style={{ originX: -0.38672, originY: -0.0625, rotate: secDeg }}
        hitPass={1}
      >
        <Image class="absolute left-0 top-0 w-[256] h-[16]" handle={TEX_HAND_SEC} hitPass={1} />
      </View>
    </View>
  );
}

function WatchFlowFace() {
  const th = flowTheme;
  return (
    <View class="absolute inset-0 w-[466] h-[466]" hitPass={1}>
      <FlowPairPanel left={66} pairIdx={0} theme={th} />
      <FlowPairPanel left={183} pairIdx={1} theme={th} />
      <FlowPairPanel left={300} pairIdx={2} theme={th} />

      <View class="absolute inset-0 w-[466] h-[466]" style={{ rotate: watchRot }} hitPass={1}>
        <View class="absolute left-0 top-[294] w-[466] h-[30] flex items-center justify-center contain-strict" hitPass={1}>
          <Text class={tw("w-[466] h-[30] text-2xl text-center", FLOW_DATE_CLS[th])} hitPass={1}>
            {fmtDateLine()}
          </Text>
        </View>
      </View>
    </View>
  );
}

function WatchBigFace() {
  const pal = bigPalette;
  const h10 = (devHour / 10) | 0;
  const h1 = devHour % 10;
  const m10 = (devMinute / 10) | 0;
  const m1 = devMinute % 10;
  return (
    <View class="absolute inset-0 w-[466] h-[466]" style={{ rotate: watchRot }} hitPass={1}>
      <Image class="absolute left-[127] top-[116] w-[128] h-[128]" handle={BN_TEX[(pal * 4 + 0) * 10 + h10]} hitPass={1} />
      <Image class="absolute left-[211] top-[116] w-[128] h-[128]" handle={BN_TEX[(pal * 4 + 1) * 10 + h1]} hitPass={1} />
      <Image class="absolute left-[127] top-[218] w-[128] h-[128]" handle={BN_TEX[(pal * 4 + 2) * 10 + m10]} hitPass={1} />
      <Image class="absolute left-[211] top-[218] w-[128] h-[128]" handle={BN_TEX[(pal * 4 + 3) * 10 + m1]} hitPass={1} />
    </View>
  );
}

function WatchSimpleFace() {
  const th = simpleTheme;
  const dotRad = (secondDotSpring.value - 90.0) * 0.017453292519943295;
  const dotX = Math.round(214.0 * Math.cos(dotRad));
  const dotY = Math.round(214.0 * Math.sin(dotRad));

  return (
    <View class="absolute inset-0 w-[466] h-[466]" style={{ rotate: watchRot }} hitPass={1}>
      <View class="absolute left-0 top-[160] w-[466] h-[98]" hitPass={1}>
        {SIMPLE_LEFT_PX.map((leftPx, slotIdx) => {
          const gi = simpleGlyphIdx(slotIdx, devHour, devMinute);
          const bottomTex = C108_TEX1[th * 12 + gi];
          return (
            <View class="absolute top-0 w-[72] h-[98]" style={{ left: leftPx }} hitPass={1}>
              <Image
                class="absolute"
                left={C108_L[gi]}
                top={C108_T0[gi]}
                width={C108_W0[gi]}
                height={C108_H0[gi]}
                handle={C108_TEX0[th * 12 + gi]}
                hitPass={1}
              />
              <Image
                class="absolute w-[64] h-[16]"
                visible={bottomTex >= 0}
                left={C108_L[gi]}
                top={C108_T1[gi]}
                handle={bottomTex}
                hitPass={1}
              />
            </View>
          );
        })}
      </View>

      <View class="absolute left-0 top-[275] w-[466] h-[30] flex items-center justify-center contain-strict" hitPass={1}>
        <Text class={tw("w-[466] h-[30] text-2xl text-center", FLOW_DATE_CLS[th])} hitPass={1}>
          {fmtDateLine()}
        </Text>
      </View>

      <Show when={simpleTips} keepAlive={true}>
        <View class="absolute left-0 top-[338] w-[466] h-[52] flex items-center justify-center contain-strict" hitPass={1}>
          <Text class="w-[466] h-[52] text-xl text-[#eae48d] text-center" hitPass={1}>
            {"Long press\nto toggle second dot"}
          </Text>
        </View>
      </Show>

      <View
        class={tw("absolute left-[226] top-[226] w-[14] h-[14] rounded-full", FLOW_DOT_CLS[th])}
        visible={simpleDot}
        style={{ translateX: dotX, translateY: dotY }}
        hitPass={1}
      />
    </View>
  );
}

export function WatchPage() {
  const themeIdx = watchFace === 1 ? flowTheme : watchFace === 3 ? simpleTheme : 0;
  return (
    <View
      class={tw("absolute inset-0 w-[466] h-[466] contain-strict", FLOW_BG_CLS[themeIdx])}
      onPress={cycleWatchTheme}
      onLongPress={() => {
        if (watchFace === 3) {
          simpleDot = !simpleDot;
          notifySwInvalidate();
        }
      }}
      onPan={handleWatchPan}
    >
      <View
        class="absolute left-[54] top-[54] w-[358] h-[358] rounded-full bg-[#1b1b1b]"
        visible={watchFace === 0 && classicMode === 0}
        hitPass={1}
      />
      <Switch keepAlive={true}>
        <Match when={watchFace === 0}>
          <WatchClassicFace />
        </Match>
        <Match when={watchFace === 1}>
          <WatchFlowFace />
        </Match>
        <Match when={watchFace === 2}>
          <WatchBigFace />
        </Match>
        <Match>
          <WatchSimpleFace />
        </Match>
      </Switch>
    </View>
  );
}
