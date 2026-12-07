// All 15 Animated Factory Panel Windows & Stacked Toast Overlay (Perceus-UI v4 Composable FBIP Elm).

import { Focus, For, Image, Match, Show, Switch, Text, View, bindTx, tw } from "../../src/index";
import { Chart, DropdownChevron, MusicSpinner, RecordSpinner } from "./components";
import {
  TAB5_MONTH_NAMES,
  devCapLeft,
  devCapLeftLen,
  devCapRight,
  devCapRightLen,
  padTwo,
} from "./device";
import {
  CALENDAR_INDICES,
  ComLine,
  EXT_PORT_INDICES,
  EXT_PORT_PINS,
  I2cLabel,
  MBUS_INDICES,
  MBUS_PINS,
  MONTH_INDICES,
  SdEntry,
  Tab5State,
  ToastItem,
  WIN_CAMERA,
  WIN_COM,
  WIN_EXT_PORT,
  WIN_HEADPHONE,
  WIN_I2C,
  WIN_MBUS,
  WIN_MIC,
  WIN_MUSIC,
  WIN_POWER_OFF,
  WIN_RTC,
  WIN_SD,
  WIN_SLEEP_RTC,
  WIN_SLEEP_SHAKE,
  WIN_SLEEP_TOUCH,
  WIN_WIFI,
  YEAR_INDICES,
  activeToasts,
  applyRtc,
  audioTick,
  calendarCurrent,
  calendarDays,
  calendarMonth,
  calendarYear,
  cameraFullscreen,
  cameraMessage,
  cameraVisible,
  comLines,
  countdown,
  dismissToast,
  dismissWindowTx,
  dropdown,
  extPortHigh,
  extPortScroll,
  gpioReady,
  i2cFound,
  i2cInternal,
  mbusHigh,
  mbusScroll,
  monthName,
  musicOn,
  panExtPortScroll,
  panHourRoller,
  panMbusScroll,
  panMinuteRoller,
  panSecondRoller,
  pickDay,
  pickMonthAt,
  pickYearAt,
  powerOff,
  recordState,
  rollerHour,
  rollerMinute,
  rollerSecond,
  rtcReady,
  scanInternal,
  scanPortA,
  sdEntries,
  sdError,
  sdMessage,
  selectedDay,
  selectedMonth,
  selectedYear,
  sendHello,
  sleepRtc,
  sleepShake,
  sleepTouchTx,
  startDualMicTest,
  startHeadphoneTest,
  stepHourRoller,
  stepMinuteRoller,
  stepSecondRoller,
  toastLeft,
  toastTop,
  toastWidth,
  toggleCameraSize,
  toggleDropdown,
  toggleExtPortAt,
  toggleMbusAt,
  toggleMusic,
  togglePortAPower,
  winHeight,
  winLeft,
  winOpacity,
  winOpen,
  winTop,
  winVisible,
  winWidth,
  yearBase,
} from "./state";

const WEEKDAY_HEADERS = ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"];

function WifiApWindow(s: Focus<Tab5State>) {
  return (
    <View class="absolute left-0 top-0 w-[640] h-[360]" hitPass={1}>
      <View
        class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#483333] items-center justify-center"
        style={{
          left: winLeft(WIN_WIFI),
          top: winTop(WIN_WIFI),
          width: winWidth(WIN_WIFI),
          height: winHeight(WIN_WIFI),
          opacity: winOpacity(WIN_WIFI),
        }}
      >
        <View class="relative shrink-0 w-[301] h-[166]">
          <View class="absolute right-[10] top-[8] w-[10] h-[10] rounded-full bg-[#FF5F57]" />
          <View class="absolute left-[16] top-[35] h-[16] flex-col justify-center">
            <Text class="text-xs text-white">Connect to:</Text>
          </View>
          <View class="absolute left-[16] top-[75] h-[16] flex-col justify-center">
            <Text class="text-xs text-white">And open url:</Text>
          </View>
          <View class="absolute left-[99.25] top-[30.25] w-[189.5] h-[25.5] rounded-[11] bg-[#725151] items-center justify-center">
            <Text class="text-xs text-white">M5Tab5-UserDemo-WiFi</Text>
          </View>
          <View class="absolute left-[119] top-[70.25] w-[168] h-[25.5] rounded-[11] bg-[#725151] items-center justify-center">
            <Text class="text-xs text-white">http://192.168.4.1</Text>
          </View>
          <View class="absolute left-[13.75] top-[111.75] w-[273.5] h-[38.5] rounded-[11] bg-[#5A4141] flex-col items-center justify-center">
            <Switch>
              <Match when={s.hud.antExt}>
                <View class="flex-col items-center justify-center">
                  <Text class="text-xs text-white">Using external antenna</Text>
                  <Text class="text-xs text-white">please make sure it's connected.</Text>
                </View>
              </Match>
              <Match>
                <Text class="text-xs text-white">Using internal antenna.</Text>
              </Match>
            </Switch>
          </View>
        </View>
      </View>
      <Show when={winOpen(WIN_WIFI)}>
        <View class="absolute left-[452.5] top-[55] w-[40] h-[40]" onPress={bindTx(s, dismissWindowTx, WIN_WIFI)} />
      </Show>
    </View>
  );
}

function RtcSettingWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_RTC),
        top: winTop(WIN_RTC),
        width: winWidth(WIN_RTC),
        height: winHeight(WIN_RTC),
        opacity: winOpacity(WIN_RTC),
      }}
    >
      <View class="relative shrink-0 w-[400] h-[240]">
        <View class="absolute left-0 top-[7.5] w-[400] h-[12] items-center justify-center">
          <Text class="text-2xs text-[#D8D8D8]">RTC Setting</Text>
        </View>
        <Switch>
          <Match when={!rtcReady}>
            <View class="absolute left-0 top-[112] w-[400] h-[16] items-center justify-center">
              <Text class="text-xs text-[#ECEBEB]">Loading ...</Text>
            </View>
          </Match>
          <Match>
            <View class="absolute left-0 top-0 w-[400] h-[240]">
              <View class="absolute left-[15] top-[27.5] w-[370] h-[165]">
                <View
                  class="absolute left-[2] top-0 w-[180] h-[20] rounded-[4] bg-[#2F3237] flex-row items-center justify-between px-[6]"
                  onPress={() => toggleDropdown(1)}
                >
                  <Text class="text-2xs text-[#EEEEEE]">{`${calendarYear}`}</Text>
                  <DropdownChevron />
                </View>
                <View
                  class="absolute left-[188] top-0 w-[180] h-[20] rounded-[4] bg-[#2F3237] flex-row items-center justify-between px-[6]"
                  onPress={() => toggleDropdown(2)}
                >
                  <Text class="text-2xs text-[#EEEEEE]">{monthName}</Text>
                  <DropdownChevron />
                </View>

                <View class="absolute left-[3] top-[24] w-[364] h-[16] flex-row">
                  {WEEKDAY_HEADERS.map((label: string) => (
                    <View class="w-[52] h-[16] items-center justify-center">
                      <Text class="text-2xs text-[#9A9A9A]">{label}</Text>
                    </View>
                  ))}
                </View>

                <View class="absolute left-[3] top-[41] w-[364] h-[120] flex-row flex-wrap">
                  {CALENDAR_INDICES.map((cellIdx: number) => (
                    <View
                      class={tw(
                        "w-[52] h-[20] items-center justify-center",
                        calendarCurrent[cellIdx] !== 0 &&
                          calendarDays[cellIdx] === selectedDay &&
                          calendarMonth === selectedMonth &&
                          calendarYear === selectedYear &&
                          "rounded-[4] border-2 border-[#2196F3] bg-[#2196F3]"
                      )}
                      onPress={() => pickDay(cellIdx)}
                    >
                      <Text
                        class={tw(
                          "text-2xs",
                          calendarCurrent[cellIdx] !== 0 ? "text-[#EEEEEE]" : "text-[#6A6A6A]"
                        )}
                      >
                        {`${calendarDays[cellIdx]}`}
                      </Text>
                    </View>
                  ))}
                </View>

                <Show when={dropdown === 1}>
                  <View class="absolute left-[2] top-[21] w-[180] h-[143] rounded-[4] bg-[#2F3237] flex-row flex-wrap px-[4] py-[2]">
                    {YEAR_INDICES.map((idx: number) => (
                      <View class="w-[34] h-[11] items-center justify-center" onPress={() => pickYearAt(idx)}>
                        <Text class="text-2xs text-[#EEEEEE]">{`${yearBase - idx}`}</Text>
                      </View>
                    ))}
                  </View>
                </Show>

                <Show when={dropdown === 2}>
                  <View class="absolute left-[188] top-[21] w-[180] h-[143] rounded-[4] bg-[#2F3237] flex-col px-[6] py-[2]">
                    {MONTH_INDICES.map((idx: number) => (
                      <View class="w-[168] h-[11.5] flex-col justify-center" onPress={() => pickMonthAt(idx)}>
                        <Text class="text-2xs text-[#EEEEEE]">{TAB5_MONTH_NAMES[idx]}</Text>
                      </View>
                    ))}
                  </View>
                </Show>
              </View>

              {/* Hour : Minute : Second Rollers (drag up/down via `onPan` or tap to increment) */}
              <View
                class="absolute left-[17.5] top-[201.5] w-[75] h-[22] rounded-[6] bg-[#2F3237] items-center justify-center"
                onPan={panHourRoller}
                onPress={stepHourRoller}
              >
                <Text class="text-xs text-white">{padTwo(rollerHour)}</Text>
              </View>
              <View class="absolute left-[95] top-[203.5] w-[10] h-[16] items-center justify-center">
                <Text class="text-xs text-[#EEEEEE]">:</Text>
              </View>
              <View
                class="absolute left-[107.5] top-[201.5] w-[75] h-[22] rounded-[6] bg-[#2F3237] items-center justify-center"
                onPan={panMinuteRoller}
                onPress={stepMinuteRoller}
              >
                <Text class="text-xs text-white">{padTwo(rollerMinute)}</Text>
              </View>
              <View class="absolute left-[185] top-[203.5] w-[10] h-[16] items-center justify-center">
                <Text class="text-xs text-[#EEEEEE]">:</Text>
              </View>
              <View
                class="absolute left-[197.5] top-[201.5] w-[75] h-[22] rounded-[6] bg-[#2F3237] items-center justify-center"
                onPan={panSecondRoller}
                onPress={stepSecondRoller}
              >
                <Text class="text-xs text-white">{padTwo(rollerSecond)}</Text>
              </View>
              <View
                class="absolute left-[301.25] top-[201.25] w-[77.5] h-[21.5] rounded-[9] bg-[#F26F42] items-center justify-center"
                onPress={applyRtc}
              >
                <Text class="text-xs text-white">Apply</Text>
              </View>
            </View>
          </Match>
        </Switch>
      </View>
    </View>
  );
}

function PowerOffWindow(s: Focus<Tab5State>) {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#783A39] bg-[#B14948] items-center justify-center"
      style={{
        left: winLeft(WIN_POWER_OFF),
        top: winTop(WIN_POWER_OFF),
        width: winWidth(WIN_POWER_OFF),
        height: winHeight(WIN_POWER_OFF),
        opacity: winOpacity(WIN_POWER_OFF),
      }}
    >
      <View class="relative shrink-0 w-[351.5] h-[145.5]">
        <View class="absolute left-[25] top-[14.75] h-[24] flex-col justify-center">
          <Text class="text-lg text-white">Your device will shut down.</Text>
        </View>
        <View class="absolute left-[25] top-[54.25] h-[16] flex-col justify-center">
          <Text class="text-xs text-white">{`Shut down automatically in ${countdown} seconds.`}</Text>
        </View>
        <View
          class="absolute left-[118] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#783A39] items-center justify-center"
          onPress={bindTx(s, dismissWindowTx, WIN_POWER_OFF)}
        >
          <Text class="text-xs text-white">Cancel</Text>
        </View>
        <View
          class="absolute left-[233.5] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#E65A57] items-center justify-center"
          onPress={powerOff}
        >
          <Text class="text-xs text-white">Shut Down</Text>
        </View>
      </View>
    </View>
  );
}

function SleepTouchWindow(s: Focus<Tab5State>) {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#54553D] bg-[#6B6D48] items-center justify-center"
      style={{
        left: winLeft(WIN_SLEEP_TOUCH),
        top: winTop(WIN_SLEEP_TOUCH),
        width: winWidth(WIN_SLEEP_TOUCH),
        height: winHeight(WIN_SLEEP_TOUCH),
        opacity: winOpacity(WIN_SLEEP_TOUCH),
      }}
    >
      <View class="relative shrink-0 w-[351.5] h-[145.5]">
        <View class="absolute left-[25] top-[14.75] h-[24] flex-col justify-center">
          <Text class="text-lg text-white">Your device will enter sleepmode.</Text>
        </View>
        <View class="absolute left-[25] top-[54.25] h-[16] flex-col justify-center">
          <Text class="text-xs text-white">Touch the screen to wake it up.</Text>
        </View>
        <View
          class="absolute left-[118] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#54553D] items-center justify-center"
          onPress={bindTx(s, dismissWindowTx, WIN_SLEEP_TOUCH)}
        >
          <Text class="text-xs text-white">Cancel</Text>
        </View>
        <View
          class="absolute left-[233.5] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#979A60] items-center justify-center"
          onPress={bindTx(s, sleepTouchTx)}
        >
          <Text class="text-xs text-white">Sleep</Text>
        </View>
      </View>
    </View>
  );
}

function SleepShakeWindow(s: Focus<Tab5State>) {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#896B4D] bg-[#B18F6C] items-center justify-center"
      style={{
        left: winLeft(WIN_SLEEP_SHAKE),
        top: winTop(WIN_SLEEP_SHAKE),
        width: winWidth(WIN_SLEEP_SHAKE),
        height: winHeight(WIN_SLEEP_SHAKE),
        opacity: winOpacity(WIN_SLEEP_SHAKE),
      }}
    >
      <View class="relative shrink-0 w-[351.5] h-[145.5]">
        <View class="absolute left-[25] top-[14.75] h-[24] flex-col justify-center">
          <Text class="text-lg text-white">Your device will shut down.</Text>
        </View>
        <View class="absolute left-[25] top-[46.25] h-[32] flex-col justify-center">
          <Text class="text-xs text-white">Please place it still before confirming.</Text>
          <Text class="text-xs text-white">Shake the device to wake it up.</Text>
        </View>
        <View
          class="absolute left-[118] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#896B4D] items-center justify-center"
          onPress={bindTx(s, dismissWindowTx, WIN_SLEEP_SHAKE)}
        >
          <Text class="text-xs text-white">Cancel</Text>
        </View>
        <View
          class="absolute left-[233.5] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#D5AA7E] items-center justify-center"
          onPress={sleepShake}
        >
          <Text class="text-xs text-white">Sleep</Text>
        </View>
      </View>
    </View>
  );
}

function SleepRtcWindow(s: Focus<Tab5State>) {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#435A73] bg-[#637991] items-center justify-center"
      style={{
        left: winLeft(WIN_SLEEP_RTC),
        top: winTop(WIN_SLEEP_RTC),
        width: winWidth(WIN_SLEEP_RTC),
        height: winHeight(WIN_SLEEP_RTC),
        opacity: winOpacity(WIN_SLEEP_RTC),
      }}
    >
      <View class="relative shrink-0 w-[351.5] h-[145.5]">
        <View class="absolute left-[25] top-[14.75] h-[24] flex-col justify-center">
          <Text class="text-lg text-white">Your device will shut down.</Text>
        </View>
        <View class="absolute left-[25] top-[54.25] h-[16] flex-col justify-center">
          <Text class="text-xs text-white">It will automatically wake up in 10 seconds.</Text>
        </View>
        <View
          class="absolute left-[118] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#435A73] items-center justify-center"
          onPress={bindTx(s, dismissWindowTx, WIN_SLEEP_RTC)}
        >
          <Text class="text-xs text-white">Cancel</Text>
        </View>
        <View
          class="absolute left-[233.5] top-[97.25] w-[91.5] h-[29] rounded-[9] bg-[#709DCE] items-center justify-center"
          onPress={sleepRtc}
        >
          <Text class="text-xs text-white">Sleep</Text>
        </View>
      </View>
    </View>
  );
}

function CameraWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_CAMERA),
        top: winTop(WIN_CAMERA),
        width: winWidth(WIN_CAMERA),
        height: winHeight(WIN_CAMERA),
        opacity: winOpacity(WIN_CAMERA),
      }}
    >
      <View class="relative shrink-0 w-[400] h-[240]">
        <View class="absolute left-0 top-[100] w-[400] h-[16] items-center justify-center">
          <Text class="text-xs text-[#EEEEEE]">{cameraMessage}</Text>
        </View>
      </View>
    </View>
  );
}

function MicTestWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_MIC),
        top: winTop(WIN_MIC),
        width: winWidth(WIN_MIC),
        height: winHeight(WIN_MIC),
        opacity: winOpacity(WIN_MIC),
      }}
    >
      <View class="relative shrink-0 w-[335] h-[85.5]">
        <View class="absolute left-[12.25] top-[12.75]">
          <Chart samples={devCapLeft} count={devCapLeftLen} _tick={audioTick} />
        </View>
        <View class="absolute left-[146.75] top-[12.75]">
          <Chart samples={devCapRight} count={devCapRightLen} _tick={audioTick} />
        </View>
        <Show when={recordState !== 0}>
          <View class="absolute left-[282] top-[23.75] w-[38] h-[38]">
            <RecordSpinner recording={recordState === 1} />
          </View>
        </Show>
        <View
          class={tw(
            "absolute left-[283] top-[24.75] w-[36] h-[36] rounded-full border-2 border-[#383838] flex-col items-center justify-center",
            recordState === 1 ? "bg-[#E17822]" : recordState === 2 ? "bg-[#32CC72]" : "bg-[#D04848]"
          )}
          onPress={startDualMicTest}
        >
          <Text class="text-2xs text-[#F4F3F3]">{recordState === 2 ? "PLAY" : "REC"}</Text>
          <Show when={recordState === 0}>
            <Text class="text-2xs text-[#F4F3F3]">3S</Text>
          </Show>
        </View>
      </View>
    </View>
  );
}

function HeadphoneTestWindow(s: Focus<Tab5State>) {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_HEADPHONE),
        top: winTop(WIN_HEADPHONE),
        width: winWidth(WIN_HEADPHONE),
        height: winHeight(WIN_HEADPHONE),
        opacity: winOpacity(WIN_HEADPHONE),
      }}
    >
      <View class="relative shrink-0 w-[201.5] h-[104]">
        <View class="absolute left-[12.5] top-[9]">
          <Chart samples={devCapLeft} count={devCapLeftLen} _tick={audioTick} />
        </View>
        <Show when={recordState !== 0}>
          <View class="absolute left-[148.75] top-[20] w-[38] h-[38]">
            <RecordSpinner recording={recordState === 1} />
          </View>
        </Show>
        <View
          class={tw(
            "absolute left-[149.75] top-[21] w-[36] h-[36] rounded-full border-2 border-[#383838] flex-col items-center justify-center",
            recordState === 1 ? "bg-[#E17822]" : recordState === 2 ? "bg-[#32CC72]" : "bg-[#D04848]"
          )}
          onPress={startHeadphoneTest}
        >
          <Text class="text-2xs text-[#F4F3F3]">{recordState === 2 ? "PLAY" : "REC"}</Text>
          <Show when={recordState === 0}>
            <Text class="text-2xs text-[#F4F3F3]">3S</Text>
          </Show>
        </View>
        <View class="absolute left-0 top-[80] w-[201.5] h-[14] items-center justify-center">
          <Text class={tw("text-2xs", s.hud.hp ? "text-[#2FC57B]" : "text-[#D04848]")}>
            {s.hud.hp ? "Headphone Connected" : "Headphone Disconnected"}
          </Text>
        </View>
      </View>
    </View>
  );
}

function SdCardScanWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_SD),
        top: winTop(WIN_SD),
        width: winWidth(WIN_SD),
        height: winHeight(WIN_SD),
        opacity: winOpacity(WIN_SD),
      }}
    >
      <View class="relative shrink-0 w-[283] h-[205.5]">
        <View class="absolute left-0 top-[7.5] w-[283] h-[12] items-center justify-center">
          <Text class="text-2xs text-[#D8D8D8]">SD-Card File Scan</Text>
        </View>
        <View class="absolute left-[7.75] top-[25.5] w-[267.5] h-[172.5] rounded-[4] bg-[#393939] overflow-hidden">
          <For each={sdEntries} key={(entry: SdEntry) => entry.id}>
            {(entry: SdEntry) => (
              <View class="h-[21] flex-row items-center pl-[12]">
                <View
                  class={tw(
                    "rounded-[1]",
                    entry.directory ? "w-[12] h-[9] bg-[#FDBE1A]" : "w-[9] h-[11] bg-[#43D2FF]"
                  )}
                />
                <View class={entry.directory ? "w-[6] h-[1]" : "w-[9] h-[1]"} />
                <Text class={tw("text-xs", entry.directory ? "text-[#FDBE1A]" : "text-[#43D2FF]")}>
                  {entry.name}
                </Text>
              </View>
            )}
          </For>
        </View>
        <Show when={sdMessage !== ""}>
          <View class="absolute left-0 top-[82.75] w-[283] h-[16] items-center justify-center">
            <Text class={tw("text-xs", sdError ? "text-[#FD4444]" : "text-[#EEEEEE]")}>{sdMessage}</Text>
          </View>
        </Show>
      </View>
    </View>
  );
}

function I2cScanWindow(s: Focus<Tab5State>) {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#1A1A1A] items-center justify-center"
      style={{
        left: winLeft(WIN_I2C),
        top: winTop(WIN_I2C),
        width: winWidth(WIN_I2C),
        height: winHeight(WIN_I2C),
        opacity: winOpacity(WIN_I2C),
      }}
    >
      <View class="relative shrink-0 w-[256] h-[178]">
        <Image
          class="absolute left-[3] top-[5.5] w-[256] h-[256]"
          src={i2cInternal ? "assets/internal-i2c-dev-chart.png" : "assets/porta-i2c-dev-chart.png"}
        />
        <For each={i2cFound} key={(label: I2cLabel) => label.address} maxRows={32}>
          {(label: Focus<I2cLabel>) => (
            <View class="absolute w-[14] h-[12] items-center justify-center" style={{ left: label.left, top: label.top }}>
              <Text class="text-2xs text-[#352B2A]">{label.text}</Text>
            </View>
          )}
        </For>
        <View class="absolute left-[47.5] top-[10] w-[61] h-[26]" onPress={scanPortA} />
        <View class="absolute left-[147.5] top-[10] w-[61] h-[26]" onPress={scanInternal} />
        <Show when={!i2cInternal}>
          <View class="absolute left-[6.5] top-[8.75] w-[32] h-[32]" onPress={togglePortAPower}>
            <Show when={s.hud.ext5vOn}>
              <Image class="w-[32] h-[32]" src="assets/porta-i2c-ext5v-on.png" />
            </Show>
          </View>
        </Show>
      </View>
    </View>
  );
}

function ExtPortWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_EXT_PORT),
        top: winTop(WIN_EXT_PORT),
        width: winWidth(WIN_EXT_PORT),
        height: winHeight(WIN_EXT_PORT),
        opacity: winOpacity(WIN_EXT_PORT),
      }}
    >
      <View class="relative shrink-0 w-[136.5] h-[190]" onPan={panExtPortScroll}>
        <View class="absolute left-0 top-0 w-[136.5] h-[273]" style={{ translateY: extPortScroll }}>
          <View class="absolute left-0 top-[7.5] w-[136.5] h-[12] items-center justify-center">
            <Text class="text-2xs text-[#D8D8D8]">Ext.Port1</Text>
          </View>
          <Switch>
            <Match when={!gpioReady}>
              <View class="absolute left-0 top-[87] w-[136.5] h-[16] items-center justify-center">
                <Text class="text-xs text-[#ECEBEB]">Loading ...</Text>
              </View>
            </Match>
            <Match>
              <View class="absolute left-0 top-0 w-[136.5] h-[273]">
                {EXT_PORT_INDICES.map((idx: number) => (
                  <View
                    class="absolute w-[115] h-[31] rounded-[9] bg-[#383838]"
                    style={{ left: 10.75, top: (55 + 81 * idx) * 0.5 }}
                  >
                    <View class="absolute left-[6] top-0 w-[36] h-[31] items-center justify-center">
                      <Text class="text-sm text-[#EEEEEE]">{`G${EXT_PORT_PINS[idx]}`}</Text>
                    </View>
                    <View
                      class={tw(
                        "absolute left-[52.5] top-[5] w-[57] h-[21] rounded-[8] items-center justify-center",
                        extPortHigh[idx] !== 0 ? "bg-[#DD380D]" : "bg-[#58B358]"
                      )}
                      onPress={() => toggleExtPortAt(idx)}
                    >
                      <Text class="text-xs text-white">{extPortHigh[idx] !== 0 ? "HIGH" : "LOW"}</Text>
                    </View>
                  </View>
                ))}
              </View>
            </Match>
          </Switch>
        </View>
      </View>
    </View>
  );
}

function MbusWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_MBUS),
        top: winTop(WIN_MBUS),
        width: winWidth(WIN_MBUS),
        height: winHeight(WIN_MBUS),
        opacity: winOpacity(WIN_MBUS),
      }}
    >
      <View class="relative shrink-0 w-[260] h-[273.5]" onPan={panMbusScroll}>
        <View class="absolute left-0 top-0 w-[260] h-[395]" style={{ translateY: mbusScroll }}>
          <View class="absolute left-0 top-[7.5] w-[260] h-[12] items-center justify-center">
            <Text class="text-2xs text-[#D8D8D8]">MBUS</Text>
          </View>
          <Switch>
            <Match when={!gpioReady}>
              <View class="absolute left-0 top-[128.75] w-[260] h-[16] items-center justify-center">
                <Text class="text-xs text-[#ECEBEB]">Loading ...</Text>
              </View>
            </Match>
            <Match>
              <View class="absolute left-0 top-0 w-[260] h-[395]">
                {MBUS_INDICES.map((idx: number) => (
                  <View
                    class="absolute w-[115] h-[31] rounded-[9] bg-[#383838]"
                    style={{
                      left: ((idx > 8 ? 136 : 384) - 115) * 0.5,
                      top: (55 + 81 * (idx % 9)) * 0.5,
                    }}
                  >
                    <View class="absolute left-[6] top-0 w-[36] h-[31] items-center justify-center">
                      <Text class="text-sm text-[#EEEEEE]">{`G${MBUS_PINS[idx]}`}</Text>
                    </View>
                    <View
                      class={tw(
                        "absolute left-[52.5] top-[5] w-[57] h-[21] rounded-[8] items-center justify-center",
                        mbusHigh[idx] !== 0 ? "bg-[#DD380D]" : "bg-[#58B358]"
                      )}
                      onPress={() => toggleMbusAt(idx)}
                    >
                      <Text class="text-xs text-white">{mbusHigh[idx] !== 0 ? "HIGH" : "LOW"}</Text>
                    </View>
                  </View>
                ))}
              </View>
            </Match>
          </Switch>
        </View>
      </View>
    </View>
  );
}

function MusicTestWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_MUSIC),
        top: winTop(WIN_MUSIC),
        width: winWidth(WIN_MUSIC),
        height: winHeight(WIN_MUSIC),
        opacity: winOpacity(WIN_MUSIC),
      }}
    >
      <View class="relative shrink-0 w-[206.5] h-[102]">
        <View class="absolute left-[12.5] top-[12.75] w-[121.5] h-[76.5] rounded-[6] bg-[#5A5A5A]" />
        <View class="absolute left-[12.5] top-[12.5]">
          <Chart samples={devCapLeft} count={devCapLeftLen} _tick={audioTick} />
        </View>
        <View class="absolute left-[12.5] top-[74] w-[121.5] h-[13] items-center justify-center">
          <Text class="text-2xs text-[#D6D6D6]">Speaker Output Capture</Text>
        </View>
        <Show when={musicOn}>
          <View class="absolute left-[148.25] top-[28.5] w-[45] h-[45]">
            <MusicSpinner />
          </View>
        </Show>
        <View
          class="absolute left-[148.75] top-[29] w-[44] h-[44] rounded-full border-[3px] border-[#383838] bg-[#31D584] flex-col items-center justify-center"
          onPress={toggleMusic}
        >
          <Text class="text-2xs text-[#0B4D2C]">{musicOn ? "STOP" : "PLAY"}</Text>
          <Show when={!musicOn}>
            <Text class="text-2xs text-[#0B4D2C]">MUSIC</Text>
          </Show>
        </View>
      </View>
    </View>
  );
}

function ComMonitorWindow() {
  return (
    <View
      class="absolute overflow-hidden rounded-[12] border-[#000000] bg-[#232323] items-center justify-center"
      style={{
        left: winLeft(WIN_COM),
        top: winTop(WIN_COM),
        width: winWidth(WIN_COM),
        height: winHeight(WIN_COM),
        opacity: winOpacity(WIN_COM),
      }}
    >
      <View class="relative shrink-0 w-[321.5] h-[217.5]">
        <View class="absolute left-[10.75] top-[9] w-[300] h-[166.5] rounded-[4] bg-[#383838] flex-col justify-end overflow-hidden px-[4] py-[4]">
          <For each={comLines} key={(line: ComLine) => line.id} maxRows={16}>
            {(line: ComLine) => <Text class="text-2xs text-[#EEEEEE]">{line.text}</Text>}
          </For>
        </View>
        <View class="absolute left-[23] top-[180.75] h-[28] flex-col justify-center">
          <Text class="text-2xs text-[#DEDEDE]">Port: RS485</Text>
          <Text class="text-2xs text-[#DEDEDE]">Baud: 115200</Text>
        </View>
        <View
          class="absolute left-[146.25] top-[183.75] w-[157] h-[24] rounded-[9] bg-[#616161] items-center justify-center"
          onPress={sendHello}
        >
          <Text class="text-xs text-[#E7E7E7]">Send "Hello M5Stack!"</Text>
        </View>
      </View>
    </View>
  );
}

export function WindowsLayer(s: Focus<Tab5State>) {
  return (
    <View class="absolute left-0 top-0 w-[640] h-[360]" hitPass={1}>
      <Show when={winVisible(WIN_WIFI)}>
        <WifiApWindow s={s} />
      </Show>

      <Show when={winOpen(WIN_RTC)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_RTC)} />
      </Show>
      <Show when={winVisible(WIN_RTC)}>
        <RtcSettingWindow />
      </Show>

      <Show when={winOpen(WIN_POWER_OFF)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_POWER_OFF)} />
      </Show>
      <Show when={winVisible(WIN_POWER_OFF)}>
        <PowerOffWindow s={s} />
      </Show>

      <Show when={winOpen(WIN_SLEEP_TOUCH)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_SLEEP_TOUCH)} />
      </Show>
      <Show when={winVisible(WIN_SLEEP_TOUCH)}>
        <SleepTouchWindow s={s} />
      </Show>

      <Show when={winOpen(WIN_SLEEP_SHAKE)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_SLEEP_SHAKE)} />
      </Show>
      <Show when={winVisible(WIN_SLEEP_SHAKE)}>
        <SleepShakeWindow s={s} />
      </Show>

      <Show when={winOpen(WIN_SLEEP_RTC)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_SLEEP_RTC)} />
      </Show>
      <Show when={winVisible(WIN_SLEEP_RTC)}>
        <SleepRtcWindow s={s} />
      </Show>

      <Show when={winOpen(WIN_CAMERA)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_CAMERA)} />
      </Show>
      <Show when={winVisible(WIN_CAMERA)}>
        <CameraWindow />
      </Show>
      <Show when={cameraVisible}>
        <View
          class={
            cameraFullscreen
              ? "absolute left-0 top-0 w-[640] h-[360] bg-black"
              : "absolute left-[200.5] top-[70] w-[380] h-[220] rounded-[6] bg-black"
          }
          onPress={toggleCameraSize}
        />
      </Show>

      <Show when={winOpen(WIN_MIC)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_MIC)} />
      </Show>
      <Show when={winVisible(WIN_MIC)}>
        <MicTestWindow />
      </Show>

      <Show when={winOpen(WIN_HEADPHONE)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_HEADPHONE)} />
      </Show>
      <Show when={winVisible(WIN_HEADPHONE)}>
        <HeadphoneTestWindow s={s} />
      </Show>

      <Show when={winOpen(WIN_SD)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_SD)} />
      </Show>
      <Show when={winVisible(WIN_SD)}>
        <SdCardScanWindow />
      </Show>

      <Show when={winOpen(WIN_I2C)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_I2C)} />
      </Show>
      <Show when={winVisible(WIN_I2C)}>
        <I2cScanWindow s={s} />
      </Show>

      <Show when={winOpen(WIN_EXT_PORT)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_EXT_PORT)} />
      </Show>
      <Show when={winVisible(WIN_EXT_PORT)}>
        <ExtPortWindow />
      </Show>
      <Show when={winVisible(WIN_MBUS)}>
        <MbusWindow />
      </Show>

      <Show when={winOpen(WIN_MUSIC)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_MUSIC)} />
      </Show>
      <Show when={winVisible(WIN_MUSIC)}>
        <MusicTestWindow />
      </Show>

      <Show when={winOpen(WIN_COM)}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" onPress={bindTx(s, dismissWindowTx, WIN_COM)} />
      </Show>
      <Show when={winVisible(WIN_COM)}>
        <ComMonitorWindow />
      </Show>
    </View>
  );
}

export function ToastOverlay() {
  return (
    <View class="absolute left-0 top-0 w-[640] h-[360]" hitPass={1}>
      <For each={activeToasts} key={(toast: ToastItem) => toast.id} maxRows={6}>
        {(toast: Focus<ToastItem>) => (
          <View
            class="absolute h-[40] rounded-[12] border-[#222222] bg-[#383838] items-center justify-center overflow-hidden"
            style={{ left: toastLeft(toast), top: toastTop(toast), width: toastWidth(toast) }}
            onPress={() => dismissToast(toast.id)}
          >
            <Text class="text-xs text-[#F4F3F3]">{toast.text}</Text>
          </View>
        )}
      </For>
    </View>
  );
}
