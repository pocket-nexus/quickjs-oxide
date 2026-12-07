// Sensor Apps — IMU Bubble/Orbit Visualizer & Audio.FFT 40-Bar Radial Analyzer.
// Notice `when(() => page === "fft", ...)` opens the microphone on enter and guarantees
// closing it on exit — zero manual cleanup tracking in router code!

import { Show, Text, View, f32, tw, twVariants } from "../../src/index";
import {
  devAccelX,
  devAccelY,
  devAccelZ,
  devGyroX,
  devGyroY,
  devGyroZ,
  devPeakHz,
  devSpectrum,
  halSetMic,
} from "./device";
import { clamp, notifySwInvalidate } from "./state";

// ---------------------------------------------------------------------------
// 1. IMU App
// ---------------------------------------------------------------------------
let imuX: number = 0;
let imuY: number = 0;
let imuSize: number = 80;
let imuOrbitDeg: number = 0;
let imuYaw: number = 0;
let imuLabels: boolean = true;

export function enterImuPage(): void {
  imuX = 0;
  imuY = 0;
  imuSize = 80;
  imuOrbitDeg = 0;
  imuYaw = 0;
  imuLabels = true;
}

export function stepImuFrame(dt: number): void {
  const dtF: f32 = dt;
  const gx: f32 = devGyroX;
  const gy: f32 = devGyroY;
  const gz: f32 = devGyroZ;
  const inv180: f32 = 1.0 / 180.0;
  const spin: f32 = Math.min(Math.max(Math.sqrt(gx * gx + gy * gy + gz * gz) * inv180, 0), 1.0);
  const targetSz: f32 = 80.0 + 40.0 * spin;
  const reach: f32 = 144.5 - targetSz * 0.5;
  const curSz: f32 = imuSize;
  const curX: f32 = imuX;
  const curY: f32 = imuY;
  const ax: f32 = Math.min(Math.max(devAccelX, -1.0), 1.0);
    const ay: f32 = Math.min(Math.max(devAccelY, -1.0), 1.0);
    const kSz: f32 = Math.min(Math.max(dtF * 3.3333333, 0), 1.0);
    const kPos: f32 = Math.min(Math.max(dtF * 10.0, 0), 1.0);
    imuSize = curSz + (targetSz - curSz) * kSz;
    imuX = curX + (reach * ax - curX) * kPos;
    imuY = curY + (reach * ay - curY) * kPos;
    if (imuLabels) {
      let yaw: f32 = imuYaw + gz * dtF;
      while (yaw >= 360.0) yaw = yaw - 360.0;
      while (yaw < 0) yaw = yaw + 360.0;
      imuYaw = yaw;
      const orb: f32 = imuOrbitDeg;
      let d: f32 = yaw - orb;
      while (d > 180.0) d = d - 360.0;
      while (d < -180.0) d = d + 360.0;
      const kOrb: f32 = Math.min(Math.max(dtF * 5.0, 0), 1.0);
      imuOrbitDeg = orb + d * kOrb;
    }
}

export function ImuPage() {
  const szF: f32 = imuSize;
  const xF: f32 = imuX;
  const yF: f32 = imuY;
  const orbDegF: f32 = imuOrbitDeg;
  const deg2rad: f32 = 0.017453292;
  const sz: number = Math.round(szF) | 0;
  const bx: number = 233 + (Math.round(xF) | 0) - (sz >> 1);
  const by: number = 233 + (Math.round(yF) | 0) - (sz >> 1);
  const cx: number = bx + (sz >> 1);
  const cy: number = by + (sz >> 1);
  const orbRad: f32 = (orbDegF - 90.0) * deg2rad;
  const orbX: number = Math.round(214.0 * Math.cos(orbRad)) | 0;
  const orbY: number = Math.round(214.0 * Math.sin(orbRad)) | 0;

  return (
    <View
      class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict"
      onPress={() => {
        imuLabels = !imuLabels;
        notifySwInvalidate();
      }}
    >
      <View
        class="absolute left-0 top-0 bg-[#ffb333]"
        style={{ width: sz, height: sz, radius: sz >> 1, translateX: bx, translateY: by }}
        hitPass={1}
      />
      <View
        class="absolute left-[224] top-[224] w-[18] h-[18] rounded-full bg-[#cbffb1]"
        visible={imuLabels}
        style={{ translateX: orbX, translateY: orbY }}
        hitPass={1}
      />
      <View
        class="absolute left-[-18] top-[-1] w-[36] h-[2] rounded-[1] bg-[#ffffff]"
        style={{ translateX: cx, translateY: cy }}
        hitPass={1}
      />
      <View
        class="absolute left-[-1] top-[-18] w-[2] h-[36] rounded-[1] bg-[#ffffff]"
        style={{ translateX: cx, translateY: cy }}
        hitPass={1}
      />
      <View class="absolute left-[89] top-[232] w-[289] h-[2] bg-[#ffffff]" hitPass={1} />
      <View class="absolute left-[232] top-[89] w-[2] h-[289] bg-[#ffffff]" hitPass={1} />

      <Show when={imuLabels} keepAlive={true}>
        <View class="absolute inset-0 w-[466] h-[466]" hitPass={1}>
          <View class="absolute left-[244] top-[94] w-[100] h-[20] contain-strict" hitPass={1}>
            <Text class="w-[100] h-[20] text-base text-[#cbffb1] text-left" hitPass={1}>
              {`X: ${devAccelX.toFixed(1)}`}
            </Text>
          </View>
          <View class="absolute left-[96] top-[241] w-[100] h-[20] contain-strict" hitPass={1}>
            <Text class="w-[100] h-[20] text-base text-[#cbffb1] text-left" hitPass={1}>
              {`Y: ${devAccelY.toFixed(1)}`}
            </Text>
          </View>
          <View class="absolute left-[244] top-[352] w-[100] h-[20] contain-strict" hitPass={1}>
            <Text class="w-[100] h-[20] text-base text-[#cbffb1] text-left" hitPass={1}>
              {`Z: ${devAccelZ.toFixed(1)}`}
            </Text>
          </View>
        </View>
      </Show>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 2. Audio.FFT App
// ---------------------------------------------------------------------------
const FFT_BAR_CLS = twVariants([
  "bg-[#c19bff]",
  "bg-[#cb93f6]",
  "bg-[#d58aec]",
  "bg-[#df82e3]",
  "bg-[#e97ae0]",
  "bg-[#f075d6]",
  "bg-[#f870c9]",
  "bg-[#ff66bc]",
]);

interface FftBarSpec {
  band: number;
  angle: number;
}

const FFT_BARS: FftBarSpec[] = [];
for (let i = 0; i < 20; i = i + 1) {
  const angle = i * 9 + 94.5;
  FFT_BARS.push({ band: i, angle });
  FFT_BARS.push({ band: i, angle: 180.0 - angle });
}

const FFT_SHUFFLE = [994, 285, 553, 11, 792, 707, 966, 641, 852, 827];
const FFT_WIDTHS = [20, 8, 4, 2];
const fftBands = new Float32Array(20);
const fftRadii = new Float32Array(20);
const fftBarLen = new Int32Array(20).fill(82);
const fftBarLvl = new Int32Array(20);
const fftReduced = new Float32Array(4);

let fftDiscScale: number = 1.0;
let fftLabels: boolean = true;
let fftBlend: number = 0;
let fftOffset: number = 0;
let fftRot: number = 0;
let fftCooldown: number = 0;
let fftHits: number = 0;

function stepFft(): void {
  const pi2F32: f32 = 6.2831853;
  const piF32: f32 = 3.1415927;
  const inv56: f32 = 3.0 / 56.0;

  for (let i = 0; i < 20; i = i + 1) {
    const tgt: f32 = devSpectrum[i];
    const cur: f32 = fftBands[i];
    const alpha: f32 = tgt > cur ? 0.6 : 0.36;
    fftBands[i] = cur + (tgt - cur) * alpha;
  }
  for (let s = 0; s < 4; s = s + 1) {
    let sum: f32 = 0;
    let wsum: f32 = 0;
    for (let k: number = 0; k < 5; k = k + 1) {
      const w: f32 = 1.0 - 0.0875 * k;
      sum = sum + fftBands[s * 5 + k] * w;
      wsum = wsum + w;
    }
    fftReduced[s] = sum / wsum;
  }
  const r0: f32 = fftReduced[0];
  const r1: f32 = fftReduced[1];
  const sc: f32 = 1.0 + Math.min(Math.max(0.08 * r0 + 0.025 * r1, 0), 0.1);
  const prevDisc: f32 = fftDiscScale;
  fftDiscScale = prevDisc + (sc - prevDisc) * 0.4;

  for (let i = 0; i < 20; i = i + 1) fftRadii[i] = 82.0;
  for (let s = 0; s < 4; s = s + 1) {
    const w: number = FFT_WIDTHS[s];
    const amp: number = Math.round(74.0 * fftReduced[s]) | 0;
    const halfW: number = w >> 1;
    const invW: f32 = pi2F32 / w;
    for (let f: number = 0; f < w; f = f + 1) {
      const idx = (((5 * s - halfW + f) % 20) + 20) % 20;
      const ang: f32 = f * invW + piF32;
      const wave: number = (Math.round(180.0 * Math.cos(ang)) | 0) + 180;
      const delta: f32 = (amp * wave) >> 9;
      fftRadii[idx] = fftRadii[idx] + delta;
    }
  }

  let blend: f32 = fftBlend + 0.035;
  if (blend > 1.0) {
    blend = blend - 1.0;
    fftOffset = (fftOffset + 1) % 10;
  }
  fftBlend = blend;
  if (fftCooldown > 0) fftCooldown = fftCooldown - 1;
  if (r0 > 0.84 && fftCooldown === 0) {
    fftHits = fftHits + 1;
    fftCooldown = 14;
    if (fftHits % 3 === 0) fftOffset = (fftOffset + 1) % 10;
  }
  if (r0 < 0.12) fftRot = (fftRot + 1) % 20;

  const off0 = FFT_SHUFFLE[fftOffset % 10];
  const off1 = FFT_SHUFFLE[(fftOffset + 1) % 10];
  const invBlend: f32 = 1.0 - blend;
  for (let i = 0; i < 20; i = i + 1) {
    const j = (i + fftRot + off0) % 20;
    const k = (i + fftRot + off1) % 20;
    const rad: f32 = fftRadii[k] * blend + fftRadii[j] * invBlend;
    fftBarLen[i] = Math.round(rad) | 0;
    let lvl: number = 0;
    if (rad < 80.0) lvl = 0;
    else if (rad < 100.0) lvl = 1 + (Math.round((rad - 80.0) * 0.1) | 0);
    else {
      lvl = 4 + (Math.round((rad - 100.0) * inv56) | 0);
      if (lvl < 4) lvl = 4;
      else if (lvl > 7) lvl = 7;
    }
    fftBarLvl[i] = lvl;
  }
}

// Scoped hardware resource: microphone opens via `sub.listen("fft-mic", subscribeFftMic, ...)`
// on entering `fft` and closes automatically on leave!
export function subscribeFftMic(): () => void {
  fftLabels = true;
  halSetMic(true);
  return () => {
    halSetMic(false);
  };
}

export function stepFftFrame(): void {
  stepFft();
}

export function FftPage() {
  return (
    <View
      class="absolute inset-0 w-[466] h-[466] bg-[#1f1528] contain-strict"
      onPress={() => {
        fftLabels = !fftLabels;
        notifySwInvalidate();
      }}
    >
      {FFT_BARS.map((b) => (
        <View
          class={tw("absolute left-[233] top-[227] h-[12] origin-left", FFT_BAR_CLS[fftBarLvl[b.band]])}
          style={{ rotate: b.angle, width: fftBarLen[b.band] }}
          hitPass={1}
        />
      ))}

      <View
        class="absolute left-[164] top-[164] w-[137] h-[137] rounded-full bg-[#f8c6e7] contain-strict"
        style={{ scale: fftDiscScale }}
        hitPass={1}
      >
        <Show when={fftLabels} keepAlive={true}>
          <View class="absolute inset-0 w-[137] h-[137]" hitPass={1}>
            <View class="absolute left-0 top-[46] w-[137] h-[34] flex items-center justify-center contain-strict" hitPass={1}>
              <Text class="w-[137] h-[34] text-2xl text-[#ae5d92] text-center" hitPass={1}>
                {`${Math.round(devPeakHz)}`}
              </Text>
            </View>
            <View class="absolute left-0 top-[82] w-[137] h-[24] flex items-center justify-center contain-strict" hitPass={1}>
              <Text class="w-[137] h-[24] text-lg text-[#d586ba] text-center" hitPass={1}>
                Hz
              </Text>
            </View>
          </View>
        </Show>
      </View>
    </View>
  );
}
