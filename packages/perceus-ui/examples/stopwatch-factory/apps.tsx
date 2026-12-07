// Utility Pages & Overlays — Boot, Guide, AlarmClock, Badge, LuckyWheel, Settings & RingingOverlay.
// Showcases multi-instance `<WheelRoller />` components, `hitRect` + `ev.rx` sliders, and Composable FBIP Elm.

import {
  GestureEvent,
  Image,
  Match,
  Show,
  Switch,
  Text,
  View,
  tw,
} from "../../src/index";
import { WheelRoller, createRoller } from "./components";
import {
  devAlarmCount,
  devAlarmEnabled,
  devAlarmHours,
  devAlarmMinutes,
  devApMessage,
  devApSsid,
  devBadgeActive,
  devBadgeCanvas,
  devBadgeClosed,
  devBadgeSlots,
  devBadgeTexture,
  devBrightness,
  devButtonSfx,
  devButtonVibrate,
  devDay,
  devHour,
  devMinute,
  devMonth,
  devSecond,
  devVolume,
  devWifiEnabled,
  devYear,
  halAddAlarm,
  halRemoveAlarm,
  halRequestBadge,
  halSetAlarmEnabled,
  halSetBadgeEditing,
  halSetBrightness,
  halSetButtonSfx,
  halSetButtonVibrate,
  halSetRtc,
  halSetVolume,
  halSetWifiEnabled,
} from "./device";
import {
  TEX_ALARM_ICON,
  TEX_GUIDE_0,
  TEX_GUIDE_1,
  TEX_GUIDE_2,
  TEX_GUIDE_3,
  TEX_WHEEL_PTR,
  resolveBadgeTexture,
} from "./glyphs";
import { localTween } from "./motion";
import {
  PAD2,
  clamp,
  dismissRinging,
  navigateTo,
  notifySwInvalidate,
  ringingHour,
  ringingMin,
} from "./state";

// ---------------------------------------------------------------------------
// 1. Boot, Guide & Global Alarm Ringing Overlay
// ---------------------------------------------------------------------------

export function BootPage() {
  return (
    <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
      <View class="absolute left-0 top-[201] w-[466] h-[36] flex items-center justify-center contain-strict">
        <Text class="w-[466] h-[36] text-2xl text-[#ffffff] text-center">StopWatch</Text>
      </View>
      <View class="absolute left-0 top-[237] w-[466] h-[22] flex items-center justify-center contain-strict">
        <Text class="w-[466] h-[22] text-base text-[#bfbfbf] text-center">Starting up ...</Text>
      </View>
      <View class="absolute left-0 top-[434] w-[466] h-[20] flex items-center justify-center contain-strict">
        <Text class="w-[466] h-[20] text-sm text-[#8b8b8b] text-center">V0.5</Text>
      </View>
    </View>
  );
}

export function GuidePage() {
  return (
    <View
      class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict"
      onPress={() => navigateTo("launcher")}
    >
      <Image class="absolute left-[46] top-[94] w-[256] h-[256]" handle={TEX_GUIDE_0} />
      <Image class="absolute left-[302] top-[94] w-[128] h-[256]" handle={TEX_GUIDE_1} />
      <Image class="absolute left-[46] top-[350] w-[256] h-[32]" handle={TEX_GUIDE_2} />
      <Image class="absolute left-[302] top-[350] w-[128] h-[32]" handle={TEX_GUIDE_3} />
    </View>
  );
}

export function RingingOverlay() {
  return (
    <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] z-50 contain-strict">
      <Image class="absolute left-[169] top-[90] w-[128] h-[32]" handle={TEX_ALARM_ICON} />
      <View class="absolute left-0 top-[160] w-[466] h-[56] flex items-center justify-center contain-strict">
        <Text class="w-[466] h-[56] text-4xl text-[#ffffff] text-center">
          {`${PAD2[ringingHour % 100]}:${PAD2[ringingMin % 100]}`}
        </Text>
      </View>
      <View
        class="absolute left-[67] top-[283] w-[333] h-[103] rounded-[52] bg-[#4ad78c]"
        onPress={dismissRinging}
      >
        <View class="absolute left-0 top-[35] w-[333] h-[32] flex items-center justify-center contain-strict">
          <Text class="w-[333] h-[32] text-2xl text-[#0f5831] text-center">OK</Text>
        </View>
      </View>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 2. AlarmClock App (2 side-by-side `<WheelRoller />` instances!)
// ---------------------------------------------------------------------------
const ALARM_ROWS = [0, 1, 2, 3, 4, 5];
const alarmHourRoller = createRoller(24, true, 7, 0, true);
const alarmMinRoller = createRoller(60, true, 0, 0, true);

let alarmAdding: boolean = false;
let alarmDeleteRow: number = -1;

export function closeAlarmSubScreen(): boolean {
  if (alarmAdding) {
    alarmAdding = false;
    return true;
  }
  if (alarmDeleteRow >= 0) {
    alarmDeleteRow = -1;
    return true;
  }
  return false;
}

export function enterAlarmPage(): void {
  alarmAdding = false;
  alarmDeleteRow = -1;
}

export function AlarmPage() {
  return (
    <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
      <Switch keepAlive={true}>
        <Match when={!alarmAdding}>
          <View class="absolute inset-0 w-[466] h-[466]">
            <View class="absolute left-0 top-[36] w-[466] h-[32] flex items-center justify-center contain-strict">
              <Text class="w-[466] h-[32] text-2xl font-bold text-[#ffffff] text-center">Alarms</Text>
            </View>
            {ALARM_ROWS.map((idx) => {
              const vis = idx < devAlarmCount;
              const on = vis && devAlarmEnabled[idx] !== 0;
              return (
                <View
                  class="absolute left-[46] w-[374] h-[119] rounded-[60] bg-[#4c4c4c]"
                  style={{ top: 88 + idx * 140 }}
                  visible={vis}
                  onLongPress={() => {
                    if (vis) {
                      alarmDeleteRow = idx;
                      notifySwInvalidate();
                    }
                  }}
                >
                  <View class="absolute left-[49] top-[37] w-[200] h-[44] contain-strict">
                    <Text class="w-[200] h-[44] text-4xl text-[#ffffff] text-left">
                      {vis ? `${PAD2[devAlarmHours[idx] % 100]}:${PAD2[devAlarmMinutes[idx] % 100]}` : ""}
                    </Text>
                  </View>
                  <View
                    class={tw(
                      "absolute left-[258] top-[38] w-[76] h-[44] rounded-[22]",
                      on ? "bg-[#4ad78c]" : "bg-[#707070]"
                    )}
                    onPress={() => {
                      if (vis) {
                        halSetAlarmEnabled(idx, !on);
                        notifySwInvalidate();
                      }
                    }}
                  />
                </View>
              );
            })}
            <View
              class="absolute left-[46] top-[88] w-[374] h-[119] rounded-[60] bg-[#4c4c4c]"
              style={{ translateY: (devAlarmCount < 6 ? devAlarmCount : 6) * 140 }}
              onPress={() => {
                alarmHourRoller.reset(24, true, 7);
                alarmMinRoller.reset(60, true, 0);
                alarmAdding = true;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[44] w-[374] h-[32] flex items-center justify-center contain-strict">
                <Text class="w-[374] h-[32] text-2xl text-[#ffffff] text-center">Add</Text>
              </View>
            </View>

            <Show when={alarmDeleteRow >= 0} keepAlive={true}>
              <View class="absolute inset-0 w-[466] h-[466] bg-[#181818] z-40 contain-strict">
                <View class="absolute left-0 top-[156] w-[466] h-[40] flex items-center justify-center">
                  <Text class="w-[466] h-[40] text-2xl text-[#ffffff] text-center">Delete Alarm?</Text>
                </View>
                <View
                  class="absolute left-[63] top-[260] w-[156] h-[70] rounded-[35] bg-[#525252]"
                  onPress={() => {
                    alarmDeleteRow = -1;
                    notifySwInvalidate();
                  }}
                >
                  <View class="absolute left-0 top-[19] w-[156] h-[32] flex items-center justify-center">
                    <Text class="w-[156] h-[32] text-2xl text-[#ffffff] text-center">Cancel</Text>
                  </View>
                </View>
                <View
                  class="absolute left-[247] top-[260] w-[156] h-[70] rounded-[35] bg-[#ff6b6b]"
                  onPress={() => {
                    if (alarmDeleteRow >= 0) halRemoveAlarm(alarmDeleteRow);
                    alarmDeleteRow = -1;
                    notifySwInvalidate();
                  }}
                >
                  <View class="absolute left-0 top-[19] w-[156] h-[32] flex items-center justify-center">
                    <Text class="w-[156] h-[32] text-2xl text-[#ffffff] text-center">Delete</Text>
                  </View>
                </View>
              </View>
            </Show>
          </View>
        </Match>
        <Match>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
            <View class="absolute left-0 top-[75] w-[466] h-[32] flex items-center justify-center contain-strict">
              <Text class="w-[466] h-[32] text-2xl font-bold text-[#ffffff] text-center">Add Alarm</Text>
            </View>
            <WheelRoller roller={alarmHourRoller} left={63} top={138} width={160} />
            <WheelRoller roller={alarmMinRoller} left={243} top={138} width={160} />
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                halAddAlarm(alarmHourRoller.value(), alarmMinRoller.value());
                alarmAdding = false;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center contain-strict">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>
      </Switch>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 3. Badge App (`onLongPress` + `when` AP editing cleanup)
// ---------------------------------------------------------------------------
let badgeDialog: boolean = false;
let badgeEditing: boolean = false;

let lastBadgeClosed: number = 0;
let lastBadgeTexKey: number = -999;

export function stepBadgeSlot(dir: number): void {
  if (badgeEditing || badgeDialog) return;
  for (let n = 1; n <= 6; n = n + 1) {
    const sl = (((devBadgeActive + dir * n) % 6) + 6) % 6;
    if (devBadgeSlots[sl] !== 0) {
      halRequestBadge(sl);
      notifySwInvalidate();
      break;
    }
  }
}

export function subscribeBadgeSession(): () => void {
  badgeDialog = false;
  badgeEditing = false;
  lastBadgeClosed = devBadgeClosed;
  lastBadgeTexKey = devBadgeTexture * 8 + devBadgeActive;
  return () => {
    if (badgeEditing) {
      badgeEditing = false;
      halSetBadgeEditing(false);
    }
  };
}

export function stepBadgePageFrame(): void {
  if (devBadgeClosed !== lastBadgeClosed) {
    lastBadgeClosed = devBadgeClosed;
    if (badgeEditing) {
      badgeEditing = false;
      halSetBadgeEditing(false);
    }
  }
  lastBadgeTexKey = devBadgeTexture * 8 + devBadgeActive;
  void lastBadgeTexKey;
}

export function BadgePage() {
  const hasImg = devBadgeTexture >= 0;
  return (
    <View
      class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict"
      onLongPress={() => {
        if (!badgeEditing) badgeDialog = true;
      }}
    >
      <Switch keepAlive={true}>
        <Match when={badgeEditing}>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#2b2b2b] contain-strict">
            <View class="absolute left-[73] top-[150] w-[320] h-[166] flex items-center justify-center contain-strict">
              <Text class="w-[320] h-[166] text-xl text-[#ffffff] text-center">
                {devApMessage !== "" ? devApMessage : `Connect to Wi-Fi:\n${devApSsid}\nhttp://192.168.4.1`}
              </Text>
            </View>
          </View>
        </Match>
        <Match when={hasImg}>
          <View
            class="absolute left-[233] top-[233] w-[512] h-[512]"
            style={{ translateX: -(devBadgeCanvas >> 1), translateY: -(devBadgeCanvas >> 1) }}
            hitPass={1}
          >
            <Image class="absolute left-0 top-0 w-[512] h-[512]" handle={resolveBadgeTexture()} hitPass={1} />
          </View>
        </Match>
        <Match>
          <View class="absolute left-[73] top-[183] w-[320] h-[100] flex items-center justify-center contain-strict" hitPass={1}>
            <Text class="w-[320] h-[100] text-2xl text-[#d9d9d9] text-center" hitPass={1}>
              Tap and hold to change image
            </Text>
          </View>
        </Match>
      </Switch>

      <Show when={badgeDialog} keepAlive={true}>
        <View class="absolute inset-0 w-[466] h-[466] bg-[#181818] z-40 contain-strict">
          <View class="absolute left-0 top-[156] w-[466] h-[40] flex items-center justify-center">
            <Text class="w-[466] h-[40] text-2xl text-[#ffffff] text-center">Upload New Badge?</Text>
          </View>
          <View
            class="absolute left-[63] top-[260] w-[156] h-[70] rounded-[35] bg-[#525252]"
            onPress={() => {
              badgeDialog = false;
            }}
          >
            <View class="absolute left-0 top-[19] w-[156] h-[32] flex items-center justify-center">
              <Text class="w-[156] h-[32] text-2xl text-[#ffffff] text-center">Cancel</Text>
            </View>
          </View>
          <View
            class="absolute left-[247] top-[260] w-[156] h-[70] rounded-[35] bg-[#4ad78c]"
            onPress={() => {
              badgeDialog = false;
              badgeEditing = true;
              halSetBadgeEditing(true);
            }}
          >
            <View class="absolute left-0 top-[19] w-[156] h-[32] flex items-center justify-center">
              <Text class="w-[156] h-[32] text-2xl text-[#0f5831] text-center">OK</Text>
            </View>
          </View>
        </View>
      </Show>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 4. LuckyWheel App (`<WheelRoller />` + `tween(..., "outCubic")`)
// ---------------------------------------------------------------------------
const wheelOptionsRoller = createRoller(17, false, 4, 2, false);
const wheelAngle = localTween(0, 2800, "outCubic");
let wheelStage: number = 0;
let wheelSeed: number = 4242;

function spinLuckyWheel(dirHint: number): void {
  if (wheelAngle.moving) return;
  wheelSeed = (wheelSeed * 75 + 74) % 65537;
  const turns = 4 + (wheelSeed % 4);
  wheelSeed = (wheelSeed * 75 + 74) % 65537;
  const extra = wheelSeed % 360;
  const dir = dirHint === 0 ? ((wheelSeed & 1) === 0 ? 1 : -1) : dirHint;
  wheelAngle.to(wheelAngle.value + dir * (turns * 360 + extra));
  notifySwInvalidate();
}

export function enterWheelPage(): void {
  wheelStage = 0;
  wheelOptionsRoller.reset(17, false, 4);
  wheelAngle.snap(0);
}

export function spinWheelByKey(dir: number): void {
  if (wheelStage === 1) {
    spinLuckyWheel(dir);
  }
}

export function WheelPage() {
  return (
    <View class="absolute inset-0 w-[466] h-[466] bg-[#3b3b3b] contain-strict">
      <Switch keepAlive={true}>
        <Match when={wheelStage === 0}>
          <View class="absolute inset-0 w-[466] h-[466]">
            <View class="absolute left-0 top-[75] w-[466] h-[32] flex items-center justify-center contain-strict">
              <Text class="w-[466] h-[32] text-2xl font-bold text-[#ffffff] text-center">
                Number of Options
              </Text>
            </View>
            <WheelRoller roller={wheelOptionsRoller} left={93} top={138} width={280} />
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                wheelStage = 1;
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center contain-strict">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>
        <Match>
          <View
            class="absolute inset-0 w-[466] h-[466] bg-[#202020] contain-strict"
            onPress={() => spinLuckyWheel(0)}
          >
            <View
              class="absolute left-[186] top-[159] w-[128] h-[128]"
              style={{ originX: -0.1328125, originY: 0.078125, rotate: wheelAngle.value }}
              hitPass={1}
            >
              <Image class="absolute left-0 top-0 w-[128] h-[128]" handle={TEX_WHEEL_PTR} hitPass={1} />
            </View>
          </View>
        </Match>
      </Switch>
    </View>
  );
}

// ---------------------------------------------------------------------------
// 5. Settings (`SetupPage`) — `ev.rx` normalized slider + 3 side-by-side `<WheelRoller />`s
// ---------------------------------------------------------------------------
interface SetupMenuItem {
  id: number;
  top: number;
  label: string;
}

const SETUP_MENU: SetupMenuItem[] = [
  { id: 0, top: 88, label: "Brightness" },
  { id: 1, top: 228, label: "Volume" },
  { id: 2, top: 368, label: "Button" },
  { id: 3, top: 508, label: "Wi-Fi" },
  { id: 4, top: 705, label: "Set Time" },
  { id: 5, top: 845, label: "Set Date" },
  { id: 6, top: 1042, label: "Version: V0.5" },
];

const timeHourRoller = createRoller(24, true, 10, 0, true);
const timeMinRoller = createRoller(60, true, 8, 0, true);
const timeSecRoller = createRoller(60, true, 0, 0, true);

const dateYearRoller = createRoller(100, false, 26, 2000, false);
const dateMonthRoller = createRoller(12, true, 0, 1, true);
const dateDayRoller = createRoller(31, false, 0, 1, true);

let setupScreen: number = 0;
let setupScrollY: number = 0;
let setupScrollOrigin: number = 0;
let setupLevel: number = 80;
let setupVersionTaps: number = 0;

export function closeSetupSubScreen(): boolean {
  if (setupScreen !== 0) {
    setupScreen = 0;
    notifySwInvalidate();
    return true;
  }
  return false;
}

function openSetupItem(id: number): void {
  if (id === 0) {
    setupLevel = devBrightness;
    setupScreen = 1;
  } else if (id === 1) {
    setupLevel = devVolume;
    setupScreen = 2;
  } else if (id === 2) {
    setupScreen = 3;
  } else if (id === 3) {
    setupScreen = 4;
  } else if (id === 4) {
    timeHourRoller.reset(24, true, devHour);
    timeMinRoller.reset(60, true, devMinute);
    timeSecRoller.reset(60, true, devSecond);
    setupScreen = 5;
  } else if (id === 5) {
    dateYearRoller.reset(100, false, clamp(devYear - 2000, 0, 99));
    dateMonthRoller.reset(12, true, clamp(devMonth - 1, 0, 11));
    dateDayRoller.reset(31, false, clamp(devDay - 1, 0, 30));
    setupScreen = 6;
  } else if (id === 6) {
    setupVersionTaps = setupVersionTaps + 1;
    if (setupVersionTaps >= 10) {
      setupVersionTaps = 0;
      setupScreen = 7;
    }
  }
  notifySwInvalidate();
}

function handleSetupMenuPan(ev: GestureEvent): void {
  if (ev.phase === "start") {
    setupScrollOrigin = setupScrollY;
  } else if (ev.phase === "move") {
    setupScrollY = clamp(setupScrollOrigin - ev.dy, 0, 793);
    notifySwInvalidate();
  }
}

function handleSetupSliderPan(ev: GestureEvent): void {
  if (setupScreen === 1) {
    setupLevel = Math.round(10 + ev.rx * 90);
    halSetBrightness(setupLevel, false);
    notifySwInvalidate();
  } else if (setupScreen === 2) {
    setupLevel = Math.round(ev.rx * 100);
    halSetVolume(setupLevel, false);
    notifySwInvalidate();
  }
}

export function enterSetupPage(): void {
  setupScreen = 0;
  setupScrollY = 0;
  setupVersionTaps = 0;
}

export function SetupPage() {
  const sliderFrac = setupScreen === 1 ? (setupLevel - 10) / 90.0 : setupLevel / 100.0;
  const sliderFillW = Math.round(clamp(sliderFrac, 0, 1) * 374);

  return (
    <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
      <Switch keepAlive={true}>
        <Match when={setupScreen === 0}>
          <View class="absolute inset-0 w-[466] h-[466] overflow-hidden" onPan={handleSetupMenuPan}>
            <View class="absolute left-0 top-0 w-[466] h-[1300]" style={{ translateY: -setupScrollY }}>
              <View class="absolute left-0 top-[36] w-[466] h-[32] flex items-center justify-center contain-strict">
                <Text class="w-[466] h-[32] text-2xl font-bold text-[#ffffff] text-center">Device</Text>
              </View>
              {SETUP_MENU.map((m) => (
                <View
                  class="absolute left-[46] w-[374] h-[119] rounded-[60] bg-[#4c4c4c]"
                  style={{ top: m.top }}
                  onPress={() => openSetupItem(m.id)}
                >
                  <View class="absolute left-0 top-[44] w-[374] h-[32] flex items-center justify-center contain-strict">
                    <Text class="w-[374] h-[32] text-2xl text-[#ffffff] text-center">{m.label}</Text>
                  </View>
                </View>
              ))}
            </View>
          </View>
        </Match>

        <Match when={setupScreen === 1 || setupScreen === 2}>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
            <View class="absolute left-0 top-[60] w-[466] h-[34] flex items-center justify-center contain-strict">
              <Text class="w-[466] h-[34] text-2xl font-bold text-[#ffffff] text-center">
                {setupScreen === 1 ? "Brightness" : "Volume"}
              </Text>
            </View>
            <View class="absolute left-0 top-[130] w-[466] h-[44] flex items-center justify-center contain-strict">
              <Text class="w-[466] h-[44] text-4xl text-[#ffffff] text-center">{`${setupLevel}`}</Text>
            </View>
            <View
              class="absolute left-[46] top-[193] w-[374] h-[64] flex items-center"
              hitRect={{ x: 46, y: 193, w: 374, h: 64 }}
              onPan={handleSetupSliderPan}
            >
              <View class="absolute left-0 top-[20] w-[374] h-[24] rounded-[12] bg-[#343434]" hitPass={1}>
                <View
                  class="absolute left-0 top-0 h-[24] rounded-[12] bg-[#4ad78c]"
                  style={{ width: sliderFillW }}
                  hitPass={1}
                />
              </View>
            </View>
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                if (setupScreen === 1) halSetBrightness(setupLevel, true);
                else halSetVolume(setupLevel, true);
                setupScreen = 0;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center contain-strict">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>

        <Match when={setupScreen === 3}>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
            <View class="absolute left-0 top-[52] w-[466] h-[34] flex items-center justify-center">
              <Text class="w-[466] h-[34] text-2xl font-bold text-[#ffffff] text-center">Button</Text>
            </View>
            <View class="absolute left-[46] top-[106] w-[374] h-[96] rounded-[48] bg-[#343434]">
              <View class="absolute left-[36] top-[32] w-[180] h-[32]">
                <Text class="w-[180] h-[32] text-2xl text-[#ffffff] text-left">Sound</Text>
              </View>
              <View
                class={tw(
                  "absolute left-[268] top-[26] w-[76] h-[44] rounded-[22]",
                  devButtonSfx ? "bg-[#4ad78c]" : "bg-[#707070]"
                )}
                onPress={() => {
                  halSetButtonSfx(!devButtonSfx, false);
                  notifySwInvalidate();
                }}
              />
            </View>
            <View class="absolute left-[46] top-[216] w-[374] h-[96] rounded-[48] bg-[#343434]">
              <View class="absolute left-[36] top-[32] w-[180] h-[32]">
                <Text class="w-[180] h-[32] text-2xl text-[#ffffff] text-left">Vibrate</Text>
              </View>
              <View
                class={tw(
                  "absolute left-[268] top-[26] w-[76] h-[44] rounded-[22]",
                  devButtonVibrate ? "bg-[#4ad78c]" : "bg-[#707070]"
                )}
                onPress={() => {
                  halSetButtonVibrate(!devButtonVibrate, false);
                  notifySwInvalidate();
                }}
              />
            </View>
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                halSetButtonSfx(devButtonSfx, true);
                halSetButtonVibrate(devButtonVibrate, true);
                setupScreen = 0;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>

        <Match when={setupScreen === 4}>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
            <View class="absolute left-0 top-[60] w-[466] h-[34] flex items-center justify-center">
              <Text class="w-[466] h-[34] text-2xl font-bold text-[#ffffff] text-center">Wi-Fi</Text>
            </View>
            <View class="absolute left-[46] top-[148] w-[374] h-[96] rounded-[48] bg-[#343434]">
              <View class="absolute left-[36] top-[32] w-[180] h-[32]">
                <Text class="w-[180] h-[32] text-2xl text-[#ffffff] text-left">
                  {devWifiEnabled ? "Enabled" : "Disabled"}
                </Text>
              </View>
              <View
                class={tw(
                  "absolute left-[268] top-[26] w-[76] h-[44] rounded-[22]",
                  devWifiEnabled ? "bg-[#4ad78c]" : "bg-[#707070]"
                )}
                onPress={() => {
                  halSetWifiEnabled(!devWifiEnabled);
                  notifySwInvalidate();
                }}
              />
            </View>
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                setupScreen = 0;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>

        <Match when={setupScreen === 5}>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
            <View class="absolute left-0 top-[68] w-[466] h-[34] flex items-center justify-center">
              <Text class="w-[466] h-[34] text-2xl font-bold text-[#ffffff] text-center">Set Time</Text>
            </View>
            <WheelRoller roller={timeHourRoller} left={58} top={138} width={110} />
            <WheelRoller roller={timeMinRoller} left={178} top={138} width={110} />
            <WheelRoller roller={timeSecRoller} left={298} top={138} width={110} />
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                halSetRtc(
                  devYear,
                  devMonth,
                  devDay,
                  timeHourRoller.value(),
                  timeMinRoller.value(),
                  timeSecRoller.value()
                );
                setupScreen = 0;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>

        <Match when={setupScreen === 6}>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
            <View class="absolute left-0 top-[68] w-[466] h-[34] flex items-center justify-center">
              <Text class="w-[466] h-[34] text-2xl font-bold text-[#ffffff] text-center">Set Date</Text>
            </View>
            <WheelRoller roller={dateYearRoller} left={48} top={138} width={132} />
            <WheelRoller roller={dateMonthRoller} left={190} top={138} width={108} />
            <WheelRoller roller={dateDayRoller} left={308} top={138} width={108} />
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                halSetRtc(
                  2000 + dateYearRoller.value(),
                  1 + dateMonthRoller.value(),
                  1 + dateDayRoller.value(),
                  devHour,
                  devMinute,
                  devSecond
                );
                setupScreen = 0;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>

        <Match>
          <View class="absolute inset-0 w-[466] h-[466] bg-[#000000] contain-strict">
            <View class="absolute left-0 top-[132] w-[466] h-[36] flex items-center justify-center">
              <Text class="w-[466] h-[36] text-2xl font-bold text-[#4ad78c] text-center">Factory Diagnostics</Text>
            </View>
            <View class="absolute left-0 top-[196] w-[466] h-[32] flex items-center justify-center">
              <Text class="w-[466] h-[32] text-2xl text-[#ffffff] text-center">Perceus-UI v0.5</Text>
            </View>
            <View
              class="absolute left-[153] top-[336] w-[160] h-[70] rounded-[35] bg-[#4ad78c]"
              onPress={() => {
                setupScreen = 0;
                notifySwInvalidate();
              }}
            >
              <View class="absolute left-0 top-[19] w-[160] h-[32] flex items-center justify-center">
                <Text class="w-[160] h-[32] text-2xl font-bold text-[#0f5831] text-center">OK</Text>
              </View>
            </View>
          </View>
        </Match>
      </Switch>
    </View>
  );
}
