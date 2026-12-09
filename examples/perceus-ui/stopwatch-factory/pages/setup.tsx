/** @jsxImportSource perceus-ui */
/**
 * Factory Setup View (`apps/stopwatch-factory/SetupView.tsx` replica).
 *
 * Includes:
 *   0. Scrollable Device / Time & Date / Firmware menu
 *   1. Brightness slider (10..100%)
 *   2. Volume slider (0..100%)
 *   3. Button SFX & Vibration toggles
 *   4. Wi-Fi toggle
 *   5. Set Time
 *   6. Set Date
 *   7. Version V0.5 -> Factory Windows BSOD Easter egg (`#0078D7`)!
 */

import { Scroll, Show, Text, View, type Focus } from "perceus-ui";
import {
  goHome,
  pad2,
  setupAdjustBrightness,
  setupAdjustDate,
  setupAdjustTime,
  setupAdjustVolume,
  setupApplyDate,
  setupApplyTime,
  setupBackToMenu,
  setupOpenScreen,
  setupToggleSfx,
  setupToggleVibrate,
  setupToggleWifi,
  type StopwatchFactoryModel,
} from "../model";
import { FactoryToggle, OkButton } from "../widgets";

export function SetupPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const sc = m.setupScreen;
  const brightFill = Math.max(
    0,
    Math.min(374, Math.floor(((m.setupBrightness - 10) * 374) / 90)),
  );
  const volFill = Math.max(
    0,
    Math.min(374, Math.floor((m.setupVolume * 374) / 100)),
  );

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-setup"
      onSwipe={(dir) => {
        if (dir === "up" && sc === 0) goHome(m);
      }}
    >
      {/* Screen 0: Setup Menu */}
      <Show when={sc === 0}>
        <Scroll
          class="absolute left-0 top-0 w-[466px] h-[466px] flex flex-col items-start"
          direction="vertical"
          viewportHeight={466}
          contentHeight={960}
        >
          <View class="w-[466px] h-[960px] shrink-0 flex flex-col items-center pt-[36px] pb-[70px] gap-3">
            <Text class="text-2xl font-bold text-white">Device</Text>

            <View
              class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => setupOpenScreen(m, 1)}
            >
              <Text class="text-2xl text-white">Brightness</Text>
            </View>
            <View
              class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => setupOpenScreen(m, 2)}
            >
              <Text class="text-2xl text-white">Volume</Text>
            </View>
            <View
              class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => setupOpenScreen(m, 3)}
            >
              <Text class="text-2xl text-white">Button</Text>
            </View>
            <View
              class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => setupOpenScreen(m, 4)}
            >
              <Text class="text-2xl text-white">Wi-Fi</Text>
            </View>

            <Text class="text-2xl font-bold text-white">{"Time & Date"}</Text>

            <View
              class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => setupOpenScreen(m, 5)}
            >
              <Text class="text-2xl text-white">Set Time</Text>
            </View>
            <View
              class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => setupOpenScreen(m, 6)}
            >
              <Text class="text-2xl text-white">Set Date</Text>
            </View>

            <Text class="text-2xl font-bold text-white">Firmware</Text>

            <View
              class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
              focusable
              onPress={() => setupOpenScreen(m, 7)}
            >
              <Text class="text-2xl text-white">Version: V0.5</Text>
            </View>

            <View
              class="w-[180px] h-[52px] shrink-0 rounded-[26px] bg-[#262626] flex items-center justify-center"
              focusable
              onPress={() => goHome(m)}
            >
              <Text class="text-lg text-[#CBD5E1]">Home</Text>
            </View>
          </View>
        </Scroll>
      </Show>

      {/* Screen 1: Brightness */}
      <Show when={sc === 1}>
        <View class="absolute left-0 top-[68px] w-[466px] h-[64px] flex items-center justify-center">
          <Text class="text-4xl text-white">{`${m.setupBrightness}%`}</Text>
        </View>
        <View class="absolute left-[46px] top-[170px] w-[374px] h-[24px] rounded-[12px] bg-[#343434]">
          <View
            class="absolute left-0 top-0 h-[24px] rounded-[12px] bg-[#4AD78C]"
            style={{ width: brightFill }}
          />
        </View>
        <View class="absolute left-[76px] top-[232px] w-[314px] h-[64px] flex flex-row items-center justify-between">
          <View
            class="w-[120px] h-[56px] rounded-[28px] bg-[#4C4C4C] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustBrightness(m, -10)}
          >
            <Text class="text-2xl font-bold text-white">-10%</Text>
          </View>
          <View
            class="w-[120px] h-[56px] rounded-[28px] bg-[#4C4C4C] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustBrightness(m, 10)}
          >
            <Text class="text-2xl font-bold text-white">+10%</Text>
          </View>
        </View>
        <OkButton label="OK" onPress={() => setupBackToMenu(m)} />
      </Show>

      {/* Screen 2: Volume */}
      <Show when={sc === 2}>
        <View class="absolute left-0 top-[68px] w-[466px] h-[64px] flex items-center justify-center">
          <Text class="text-4xl text-white">{`${m.setupVolume}%`}</Text>
        </View>
        <View class="absolute left-[46px] top-[170px] w-[374px] h-[24px] rounded-[12px] bg-[#343434]">
          <View
            class="absolute left-0 top-0 h-[24px] rounded-[12px] bg-[#4AD78C]"
            style={{ width: volFill }}
          />
        </View>
        <View class="absolute left-[76px] top-[232px] w-[314px] h-[64px] flex flex-row items-center justify-between">
          <View
            class="w-[120px] h-[56px] rounded-[28px] bg-[#4C4C4C] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustVolume(m, -10)}
          >
            <Text class="text-2xl font-bold text-white">-10%</Text>
          </View>
          <View
            class="w-[120px] h-[56px] rounded-[28px] bg-[#4C4C4C] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustVolume(m, 10)}
          >
            <Text class="text-2xl font-bold text-white">+10%</Text>
          </View>
        </View>
        <OkButton label="OK" onPress={() => setupBackToMenu(m)} />
      </Show>

      {/* Screen 3: Button SFX & Vibration */}
      <Show when={sc === 3}>
        <View class="absolute left-[46px] top-[88px] w-[374px] h-[100px]">
          <Text class="absolute left-[24px] top-[34px] w-[220px] h-[32px] text-2xl text-white">
            Button SFX
          </Text>
          <FactoryToggle
            left={262}
            top={28}
            on={m.setupSfx}
            onToggle={() => setupToggleSfx(m)}
          />
        </View>
        <View class="absolute left-[46px] top-[196px] w-[374px] h-[100px]">
          <Text class="absolute left-[24px] top-[34px] w-[220px] h-[32px] text-2xl text-white">
            Vibration
          </Text>
          <FactoryToggle
            left={262}
            top={28}
            on={m.setupVibrate}
            onToggle={() => setupToggleVibrate(m)}
          />
        </View>
        <OkButton label="OK" onPress={() => setupBackToMenu(m)} />
      </Show>

      {/* Screen 4: Wi-Fi */}
      <Show when={sc === 4}>
        <View class="absolute left-0 top-[56px] w-[466px] h-[34px] flex items-center justify-center">
          <Text class="text-2xl font-bold text-white">Wi-Fi</Text>
        </View>
        <View class="absolute left-[46px] top-[118px] w-[374px] h-[100px]">
          <Text class="absolute left-[24px] top-[34px] w-[220px] h-[32px] text-2xl text-white">
            Wi-Fi Radio
          </Text>
          <FactoryToggle
            left={262}
            top={28}
            on={m.setupWifi}
            onToggle={() => setupToggleWifi(m)}
          />
        </View>
        <View class="absolute left-[53px] top-[230px] w-[360px] h-[60px] flex items-center justify-center">
          <Text class="text-xl text-center text-[#D0D0D0]">
            {m.setupWifi ? "Wi-Fi Enabled" : "Wi-Fi Disabled"}
          </Text>
        </View>
        <OkButton label="OK" onPress={() => setupBackToMenu(m)} />
      </Show>

      {/* Screen 5: Set Time */}
      <Show when={sc === 5}>
        <View class="absolute left-0 top-[60px] w-[466px] h-[34px] flex items-center justify-center">
          <Text class="text-2xl font-bold text-white">Set Time</Text>
        </View>
        <View class="absolute left-[66px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3">
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustTime(m, 1, 0)}
          >
            <Text class="text-2xl font-bold text-white">+</Text>
          </View>
          <Text class="text-4xl text-white">{pad2(m.setupEditHour)}</Text>
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustTime(m, -1, 0)}
          >
            <Text class="text-2xl font-bold text-white">-</Text>
          </View>
        </View>
        <View class="absolute left-[250px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3">
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustTime(m, 0, 1)}
          >
            <Text class="text-2xl font-bold text-white">+</Text>
          </View>
          <Text class="text-4xl text-white">{pad2(m.setupEditMinute)}</Text>
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustTime(m, 0, -1)}
          >
            <Text class="text-2xl font-bold text-white">-</Text>
          </View>
        </View>
        <OkButton label="OK" onPress={() => setupApplyTime(m)} />
      </Show>

      {/* Screen 6: Set Date */}
      <Show when={sc === 6}>
        <View class="absolute left-0 top-[60px] w-[466px] h-[34px] flex items-center justify-center">
          <Text class="text-2xl font-bold text-white">Set Date</Text>
        </View>
        <View class="absolute left-[66px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3">
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustDate(m, 1, 0)}
          >
            <Text class="text-2xl font-bold text-white">+</Text>
          </View>
          <Text class="text-4xl text-white">{pad2(m.setupEditMonth)}</Text>
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustDate(m, -1, 0)}
          >
            <Text class="text-2xl font-bold text-white">-</Text>
          </View>
        </View>
        <View class="absolute left-[250px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3">
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustDate(m, 0, 1)}
          >
            <Text class="text-2xl font-bold text-white">+</Text>
          </View>
          <Text class="text-4xl text-white">{pad2(m.setupEditDay)}</Text>
          <View
            class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
            focusable
            onPress={() => setupAdjustDate(m, 0, -1)}
          >
            <Text class="text-2xl font-bold text-white">-</Text>
          </View>
        </View>
        <OkButton label="OK" onPress={() => setupApplyDate(m)} />
      </Show>

      {/* Screen 7: Factory Windows BSOD Easter Egg */}
      <Show when={sc === 7}>
        <View
          class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#0078D7]"
          focusable
          onPress={() => setupBackToMenu(m)}
        >
          <Text class="absolute left-[82px] top-[88px] w-[120px] h-[72px] text-4xl text-white">
            {":("}
          </Text>
          <Text class="absolute left-[82px] top-[196px] w-[320px] h-[84px] text-sm text-white">
            {"Your StopWatch ran into a problem and\nneeds to restart. We're just collecting\nsome error info, then we'll restart."}
          </Text>
          <Text class="absolute left-[82px] top-[292px] w-[300px] h-[24px] text-sm text-white">
            {`${m.setupBsodPct}% complete`}
          </Text>
          <Text class="absolute left-[82px] top-[336px] w-[320px] h-[36px] text-2xs text-white">
            {"Stop code: I_DONT_REALLY_KNOW"}
          </Text>
        </View>
      </Show>
    </View>
  );
}
