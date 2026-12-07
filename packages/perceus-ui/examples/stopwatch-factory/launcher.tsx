// Launcher Carousel & Status Bar (Perceus-UI v4 Composable FBIP Elm).

import { Focus, GestureEvent, Image, Show, Text, View, tw } from "../../src/index";
import { devBattery, devCharging } from "./device";
import { LAUNCHER_ICON_TEX, TEX_ARROW_L, TEX_ARROW_R, TEX_BAT_LIGHTNING } from "./glyphs";
import { localSpring, localTween } from "./motion";
import { APPS, APP_COUNT, StopwatchAppState, clamp, navigateTo, notifySwInvalidate } from "./state";

const TOTAL_W: number = 466 * APP_COUNT;

const launcherScroll = localTween(0, 300, "lvOut");
export const statusBarY = localSpring(-85, { duration: 0.3, bounce: 0.1 });

let dragOrigin: number = 0;
let pressPage: number = 0;
let draggingCarousel: boolean = false;
let trackingTopPull: boolean = false;
let lastChargingSeen: boolean = false;
let pullOpenRequested: boolean = false;
let tapCloseRequested: boolean = false;

export function consumeStatusBarRequests(): { pullOpen: boolean; tapClose: boolean; chargerPlugged: boolean } {
  const pull = pullOpenRequested;
  const close = tapCloseRequested;
  pullOpenRequested = false;
  tapCloseRequested = false;
  const plugged = devCharging && !lastChargingSeen;
  lastChargingSeen = devCharging;
  return { pullOpen: pull, tapClose: close, chargerPlugged: plugged };
}

export function resetLauncherBarMotion(): void {
  trackingTopPull = false;
  draggingCarousel = false;
  statusBarY.snap(-85);
}

function scrollLauncherTo(target: number): void {
  const cur = launcherScroll.value;
  const dist = target > cur ? target - cur : cur - target;
  launcherScroll.to(target, { duration: clamp(dist * 0.8, 200, 400), ease: "lvOut" });
  notifySwInvalidate();
}

export function scrollLauncherBy(dir: number): void {
  const p = Math.floor((launcherScroll.value + 233) / 466);
  scrollLauncherTo((p + dir) * 466);
}

function openLauncherApp(idx: number): void {
  if (!launcherScroll.moving && !draggingCarousel && idx >= 0 && idx < APP_COUNT) {
    navigateTo(APPS[idx].target);
  }
}

const OPEN_APP_HANDLERS: Array<() => void> = APPS.map((_a, idx) => () => openLauncherApp(idx));

function handleLauncherPan(ev: GestureEvent): void {
  if (ev.phase === "start") {
    trackingTopPull = ev.startY >= 0 && ev.startY <= 20;
    draggingCarousel = false;
    dragOrigin = launcherScroll.value;
    pressPage = Math.floor((launcherScroll.value + 233) / 466);
    return;
  }
  if (ev.phase === "move") {
    if (trackingTopPull) return;
    const adx = ev.dx < 0 ? -ev.dx : ev.dx;
    const ady = ev.dy < 0 ? -ev.dy : ev.dy;
    if (!draggingCarousel && adx > 10 && adx > ady) {
      draggingCarousel = true;
      dragOrigin = launcherScroll.value + (ev.dx > 0 ? 10 : -10);
    }
    if (draggingCarousel) {
      launcherScroll.snap(dragOrigin - ev.dx);
      notifySwInvalidate();
    }
    return;
  }
  if (trackingTopPull) {
    trackingTopPull = false;
    const adx = ev.dx < 0 ? -ev.dx : ev.dx;
    if (ev.dy > 50 && ev.dy > adx) {
      pullOpenRequested = true;
      notifySwInvalidate();
    }
    return;
  }
  if (draggingCarousel) {
    draggingCarousel = false;
    const glide = -ev.vx * 33.0 * 9.0;
    let p = Math.floor((launcherScroll.value + glide + 233) / 466);
    p = clamp(p, pressPage - 1, pressPage + 1);
    scrollLauncherTo(p * 466);
  }
}

let curLauncherScroll: number = 0;
let curLauncherIdx: number = 0;

export function LauncherPage(s: Focus<StopwatchAppState>) {
  let scrollVal = launcherScroll.value;
  if (!draggingCarousel && !launcherScroll.moving && (scrollVal > TOTAL_W * 4 || scrollVal < -TOTAL_W * 4)) {
    scrollVal = scrollVal - TOTAL_W * Math.floor(scrollVal / TOTAL_W);
    launcherScroll.snap(scrollVal);
  }
  const pageSlot = Math.floor((scrollVal + 233) / 466);
  const appIdx = ((pageSlot % APP_COUNT) + APP_COUNT) % APP_COUNT;
  curLauncherScroll = scrollVal;
  curLauncherIdx = appIdx;
  const distCenter = Math.abs(scrollVal - pageSlot * 466);
  const titleOpacity = distCenter > 150 ? 0 : distCenter > 70 ? 1.0 - (distCenter - 70) / 80.0 : 1.0;
  const sbRendered = s.statusBarBooted && (s.statusBarOpen || statusBarY.moving);

  return (
    <View
      class="absolute inset-0 w-[466] h-[466] bg-[#000000] overflow-hidden contain-strict"
      onPan={handleLauncherPan}
    >
      {APPS.map((_app, idx) => {
        let off = idx * 466 - curLauncherScroll;
        off = off - TOTAL_W * Math.floor((off + TOTAL_W * 0.5) / TOTAL_W);
        const rx = Math.round(off);
        return (
          <View
            class="absolute left-[105] top-[90] w-[256] h-[256]"
            visible={rx > -400 && rx < 400}
            style={{ translateX: rx }}
            onPress={OPEN_APP_HANDLERS[idx]}
          >
            <Image class="absolute left-0 top-0 w-[256] h-[256]" handle={LAUNCHER_ICON_TEX[idx]} />
          </View>
        );
      })}

      <View class="absolute left-[7] top-[153] w-[52] h-[160]" onPress={() => scrollLauncherBy(-1)}>
        <Image class="absolute left-[10] top-[16] w-[32] h-[128]" handle={TEX_ARROW_L} />
      </View>
      <View class="absolute left-[407] top-[153] w-[52] h-[160]" onPress={() => scrollLauncherBy(1)}>
        <Image class="absolute left-[10] top-[16] w-[32] h-[128]" handle={TEX_ARROW_R} />
      </View>

      <View
        class="absolute left-0 top-[372] w-[466] h-[34] flex items-center justify-center contain-strict"
        style={{ opacity: titleOpacity }}
        hitPass={1}
      >
        <Text class="w-[466] h-[34] text-2xl font-bold text-[#ffffff] text-center" hitPass={1}>
          {APPS[appIdx].title}
        </Text>
      </View>

      {APPS.map((_app, idx) => (
        <View
          class={tw(
            "absolute top-[424] w-[8] h-[8] rounded-full",
            idx === curLauncherIdx ? "bg-[#ffffff]" : "bg-[#555555]"
          )}
          style={{ left: 162 + idx * 16 }}
          hitPass={1}
        />
      ))}

      <Show when={sbRendered} keepAlive={true}>
        <View
          class="absolute left-[154] top-0 w-[158] h-[65] rounded-[27] bg-[#edf4ff] z-30 contain-strict"
          style={{ translateY: Math.round(statusBarY.value) }}
          onPress={() => {
            tapCloseRequested = true;
            notifySwInvalidate();
          }}
        >
          <View class="absolute left-[52] top-[35] w-[30] h-[12] rounded-[4] bg-[#edf4ff] border-[#385179]">
            <View
              class={tw(
                "absolute left-[2] top-[2] h-[8] rounded-[3]",
                devCharging ? "bg-[#19c25f]" : "bg-[#385179]"
              )}
              style={{ width: ((devBattery * 26) / 100) | 0 }}
            />
          </View>
          <View class="absolute left-[80] top-[39] w-[4] h-[4] rounded-full bg-[#edf4ff] border-[#385179]" />
          <Image
            class="absolute left-[59] top-[33] w-[16] h-[16]"
            visible={devCharging}
            handle={TEX_BAT_LIGHTNING}
          />
          <View class="absolute left-[96] top-[30] w-[44] h-[22] contain-strict">
            <Text class="w-[44] h-[22] text-base text-[#385179] text-left">{`${devBattery}%`}</Text>
          </View>
        </View>
      </Show>
    </View>
  );
}
