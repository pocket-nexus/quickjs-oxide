// Startup Boot Animation & 640x360 Factory Launcher HUD (Perceus-UI v4 Composable FBIP Elm).

import { Focus, Image, Show, Text, View, bindTx } from "../../src/index";
import {
  Tab5State,
  WIN_CAMERA,
  WIN_COM,
  WIN_EXT_PORT,
  WIN_HEADPHONE,
  WIN_I2C,
  WIN_MIC,
  WIN_MUSIC,
  WIN_POWER_OFF,
  WIN_RTC,
  WIN_SD,
  WIN_SLEEP_RTC,
  WIN_SLEEP_SHAKE,
  WIN_SLEEP_TOUCH,
  accelXText,
  accelYText,
  accelZText,
  brightnessDownTx,
  brightnessUpTx,
  cpuText,
  currentText,
  dateText,
  formatPctStep,
  openPanelTx,
  panelName,
  showWifiInfoTx,
  skipStartupTx,
  timeText,
  toggleAntennaTx,
  toggleChargeTx,
  toggleExt5vTx,
  toggleQuickChargeTx,
  toggleUsbA5vTx,
  voltageText,
  volumeDownTx,
  volumeUpTx,
} from "./state";

export function StartupScreen(s: Focus<Tab5State>) {
  const h = s.hud;
  const tabOp = h.tabFade < 0 ? 0 : h.tabFade > 1 ? 1 : h.tabFade;
  return (
    <View class="absolute left-0 top-0 w-[640] h-[360] bg-white" onPress={bindTx(s, skipStartupTx)}>
      <View
        class="absolute left-[252] top-0 w-[128] h-[64]"
        style={{ top: h.tabY * 0.5, opacity: tabOp }}
      >
        <Image class="w-[128] h-[64]" src="assets/logo-tab.png" />
      </View>
      <View class="absolute left-0 top-[154] w-[32] h-[64]" style={{ left: (610 + h.logo5X) * 0.5 }}>
        <Image class="w-[32] h-[64]" src="assets/logo-5.png" />
      </View>
      <View class="absolute left-[590] top-[332] w-[40] h-[16] items-center justify-center">
        <Text class="text-xs text-[#CCCCCC]">V0.5</Text>
      </View>
    </View>
  );
}

export function LauncherHud(s: Focus<Tab5State>) {
  const h = s.hud;
  return (
    <View class="absolute left-0 top-0 w-[640] h-[360]">
      {/* Tiled 256px/128px launcher background textures */}
      <Image class="absolute left-0 top-0 w-[256] h-[256]" src="assets/launcher-bg-0-0.png" />
      <Image class="absolute left-[256] top-0 w-[256] h-[256]" src="assets/launcher-bg-0-1.png" />
      <Image class="absolute left-[512] top-0 w-[128] h-[256]" src="assets/launcher-bg-0-2.png" />
      <Image class="absolute left-0 top-[256] w-[256] h-[128]" src="assets/launcher-bg-1-0.png" />
      <Image class="absolute left-[256] top-[256] w-[256] h-[128]" src="assets/launcher-bg-1-1.png" />
      <Image class="absolute left-[512] top-[256] w-[128] h-[128]" src="assets/launcher-bg-1-2.png" />

      {/* PanelRtc */}
      <View class="absolute left-[437.5] top-[47.5] w-[100] h-[16] items-center justify-center">
        <Text class="text-xs text-[#D86037]">{timeText}</Text>
      </View>
      <View class="absolute left-[437.5] top-[61.5] w-[100] h-[14] items-center justify-center">
        <Text class="text-2xs text-[#D86037]">{dateText}</Text>
      </View>
      <View
        class="absolute left-[505.25] top-[42.25] w-[51.5] h-[47.5]"
        onPress={bindTx(s, openPanelTx, WIN_RTC)}
      />

      {/* PanelLcdBacklight */}
      <View
        class="absolute left-[597.5] top-[221.5] w-[40] h-[24] items-center justify-center"
        style={{ translateY: h.briShift * 0.5 }}
      >
        <Text class="text-lg text-[#FEFEFE]">{formatPctStep(h.bri)}</Text>
      </View>
      <View class="absolute right-[3.5] top-[210] w-[150] h-[14] items-end flex-col justify-center">
        <Text class="text-2xs text-[#55866D]">{panelName}</Text>
      </View>
      <View class="absolute left-[552.25] top-[246.75] w-[40.5] h-[42.5]" onPress={bindTx(s, brightnessUpTx)} />
      <View class="absolute left-[599.25] top-[246.75] w-[40.5] h-[42.5]" onPress={bindTx(s, brightnessDownTx)} />

      {/* PanelSpeakerVolume */}
      <View
        class="absolute left-[608] top-[295.5] w-[30] h-[16] items-center justify-center"
        style={{ translateY: h.volShift * 0.5 }}
      >
        <Text class="text-xs text-[#FEFEFE]">{formatPctStep(h.vol)}</Text>
      </View>
      <View class="absolute left-[552.25] top-[315.75] w-[40.5] h-[42.5]" onPress={bindTx(s, volumeUpTx)} />
      <View class="absolute left-[599.25] top-[315.75] w-[40.5] h-[42.5]" onPress={bindTx(s, volumeDownTx)} />

      {/* PanelPowerMonitor */}
      <View class="absolute right-[221] top-[4.5] w-[80] h-[16] items-end flex-col justify-center">
        <Text class="text-xs text-[#333333]">{voltageText}</Text>
      </View>
      <View class="absolute right-[221] top-[20.5] w-[80] h-[16] items-end flex-col justify-center">
        <Text class="text-xs text-[#333333]">{currentText}</Text>
      </View>
      <View class="absolute left-[292.5] top-[214] w-[30] h-[14] items-center justify-center">
        <Text class="text-2xs text-[#535353]">{cpuText}</Text>
      </View>
      <Show when={h.charging}>
        <View class="absolute left-0 top-0 w-[640] h-[360]" hitPass={1}>
          <Image class="absolute left-[458] top-[34.5] w-[16] h-[16]" src="assets/chg-arrow-up.png" />
          <Image class="absolute left-[423] top-[43] w-[16] h-[16]" src="assets/chg-arrow-down.png" />
        </View>
      </Show>

      {/* PanelImu */}
      <View class="absolute left-[509.5] top-[249.5] w-[60] h-[14] flex-col justify-center">
        <Text class="text-2xs text-[#606060]">{accelXText}</Text>
      </View>
      <View class="absolute left-[475.5] top-[282] w-[60] h-[14] flex-col justify-center">
        <Text class="text-2xs text-[#606060]">{accelYText}</Text>
      </View>
      <View class="absolute left-[509.5] top-[295.5] w-[60] h-[14] flex-col justify-center">
        <Text class="text-2xs text-[#606060]">{accelZText}</Text>
      </View>
      <View
        class="absolute left-[491] top-[264.5] w-[29] h-[29] rounded-full bg-[#FF589D]"
        style={{ translateX: h.dotX * 0.5, translateY: h.dotY * 0.5, scale: h.dotSize / 58.0 }}
      />

      {/* PanelSwitches (in-place texture swap with 0 node churn) */}
      <Image
        class="absolute left-[443.75] top-[133] w-[64] h-[32]"
        src={h.chgOn ? "assets/sw-chg-on.png" : "assets/sw-chg-off.png"}
      />
      <Image
        class="absolute left-[443.75] top-[79] w-[64] h-[32]"
        src={h.qcOn ? "assets/sw-qc-on.png" : "assets/sw-qc-off.png"}
      />
      <Image
        class="absolute left-[247.75] top-[201.5] w-[64] h-[32]"
        src={h.ext5vOn ? "assets/sw-on.png" : "assets/sw-off.png"}
      />
      <Image
        class="absolute left-[200.25] top-[156] w-[64] h-[32]"
        src={h.usbA5vOn ? "assets/sw-on.png" : "assets/sw-off.png"}
      />
      <Image
        class="absolute left-[109.75] top-[74] w-[64] h-[32]"
        src={h.antExt ? "assets/sw-rf-h.png" : "assets/sw-rf-l.png"}
      />

      <View class="absolute left-[430] top-[124.75] w-[65] h-[37.5]" onPress={bindTx(s, toggleChargeTx)} />
      <View class="absolute left-[430] top-[70.75] w-[65] h-[37.5]" onPress={bindTx(s, toggleQuickChargeTx)} />
      <View class="absolute left-[234] top-[193.25] w-[65] h-[37.5]" onPress={bindTx(s, toggleExt5vTx)} />
      <View class="absolute left-[186.5] top-[147.75] w-[65] h-[37.5]" onPress={bindTx(s, toggleUsbA5vTx)} />
      <View class="absolute left-[96] top-[65.75] w-[65] h-[37.5]" onPress={bindTx(s, toggleAntennaTx)} />
      <View class="absolute left-[150.5] top-[71.5] w-[30] h-[30]" onPress={bindTx(s, showWifiInfoTx)} />

      <Show when={h.usbC}>
        <Image class="absolute left-[2] top-[173.5] w-[16] h-[16]" src="assets/arrow-state-on.png" />
      </Show>
      <Show when={h.usbA}>
        <Image class="absolute left-[2] top-[86] w-[16] h-[16]" src="assets/arrow-state-on.png" />
      </Show>
      <Show when={h.hp}>
        <Image class="absolute left-[2] top-[249] w-[16] h-[16]" src="assets/arrow-state-on.png" />
      </Show>

      {/* Panel Window Triggers */}
      <View class="absolute left-[564.5] top-[3] w-[73] h-[35]" onPress={bindTx(s, openPanelTx, WIN_POWER_OFF)} />
      <View class="absolute left-[564.5] top-[40] w-[73] h-[35]" onPress={bindTx(s, openPanelTx, WIN_SLEEP_TOUCH)} />
      <View class="absolute left-[564.5] top-[76.5] w-[73] h-[35]" onPress={bindTx(s, openPanelTx, WIN_SLEEP_SHAKE)} />
      <View class="absolute left-[564.5] top-[113.5] w-[73] h-[35]" onPress={bindTx(s, openPanelTx, WIN_SLEEP_RTC)} />
      <View class="absolute left-[598.25] top-[160.75] w-[41.5] h-[48.5]" onPress={bindTx(s, openPanelTx, WIN_CAMERA)} />
      <View class="absolute left-[217.25] top-[0.75] w-[51.5] h-[47.5]" onPress={bindTx(s, openPanelTx, WIN_MIC)} />
      <View class="absolute left-[140] top-[305.5] w-[50] h-[50]" onPress={bindTx(s, openPanelTx, WIN_HEADPHONE)} />
      <View class="absolute left-[272] top-[305] w-[50] h-[50]" onPress={bindTx(s, openPanelTx, WIN_SD)} />
      <View class="absolute left-[42.5] top-[269.5] w-[50] h-[50]" onPress={bindTx(s, openPanelTx, WIN_I2C)} />
      <View class="absolute left-[501.5] top-[97.5] w-[50] h-[50]" onPress={bindTx(s, openPanelTx, WIN_EXT_PORT)} />
      <View class="absolute left-[407.5] top-[294.5] w-[50] h-[50]" onPress={bindTx(s, openPanelTx, WIN_MUSIC)} />
      <View class="absolute left-[543.5] top-[157.5] w-[50] h-[50]" onPress={bindTx(s, openPanelTx, WIN_COM)} />
    </View>
  );
}
