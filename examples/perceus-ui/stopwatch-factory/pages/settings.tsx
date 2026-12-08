/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Page 6: System Settings
 *
 * Brightness & Volume `Slider`s, Haptics & Button SFX `Toggle`s, Watch Face
 * Theme selector, RTC hour adjust, and firmware diagnostics unlock card.
 */

import { For, Scroll, Show, Text, View, type Focus } from "perceus-ui";
import { Badge, Button, Card, Slider, Toggle } from "perceus-ui/kit";
import {
  navigateBack,
  pad2,
  setManualClockHour,
  setWatchBrightness,
  setWatchButtonSfx,
  setWatchHaptics,
  setWatchPalette,
  setWatchVolume,
  tapFirmwareVersion,
  type StopwatchFactoryModel,
} from "../model";
import { WATCH_PALETTES } from "../theme";

export function SettingsPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const s = m.settings;

  return (
    <View
      class="w-[466px] h-[466px] rounded-full bg-black p-7 flex-col items-center justify-between"
      debugName="page-settings"
    >
      <View class="flex-row items-center gap-2">
        <Text class="text-sm font-bold text-[#818cf8]">SETTINGS</Text>
        <Badge text={`BAT ${m.power.batteryPct}%`} tone="success" />
      </View>

      <Scroll
        class="w-80"
        viewportHeight={310}
        contentHeight={520}
        debugName="settings-scroll"
      >
        <View class="flex-col gap-2.5">
          <Card title="Display & Audio">
            <Slider
              label="AMOLED Brightness"
              value={s.brightness}
              min={10}
              max={100}
              step={10}
              width={160}
              showValue
              debugName="settings-brightness"
              onChange={(v) => setWatchBrightness(m, v)}
            />
            <Slider
              label="ES8311 Volume"
              value={s.volume}
              min={0}
              max={100}
              step={5}
              width={160}
              showValue
              debugName="settings-volume"
              onChange={(v) => setWatchVolume(m, v)}
            />
          </Card>

          <Card title="Tactile Feedback">
            <Toggle
              label="Vibration Haptics"
              checked={s.haptics}
              debugName="settings-haptics"
              onChange={(on) => setWatchHaptics(m, on)}
            />
            <Toggle
              label="Key Click Tone"
              checked={s.buttonSfx}
              debugName="settings-sfx"
              onChange={(on) => setWatchButtonSfx(m, on)}
            />
          </Card>

          <Card title="Watch Face Theme">
            <View class="flex-row flex-wrap gap-1.5">
              <For each={WATCH_PALETTES} key={(pal) => pal.id}>
                {(pal) => (
                  <Button
                    label={pal.label}
                    variant={s.palette === pal.id ? "primary" : "secondary"}
                    debugName={`palette-${pal.id}`}
                    onPress={() => setWatchPalette(m, pal.id)}
                  />
                )}
              </For>
            </View>
          </Card>

          <Card title="RTC Time Zone Offset">
            <View class="flex-row items-center justify-between">
              <Text class="text-sm font-bold text-white" debugName="settings-rtc-time">
                {`${pad2(m.clock.hour)}:${pad2(m.clock.minute)}:${pad2(m.clock.second)}`}
              </Text>
              <View class="flex-row gap-1.5">
                <Button
                  label="-1h"
                  variant="secondary"
                  debugName="rtc-hour-dec"
                  onPress={() => setManualClockHour(m, -1)}
                />
                <Button
                  label="+1h"
                  variant="secondary"
                  debugName="rtc-hour-inc"
                  onPress={() => setManualClockHour(m, 1)}
                />
              </View>
            </View>
          </Card>

          <Card
            title="StopWatch Factory v1.0"
            subtitle="quickjs-oxide · Perceus-UI Linear TEA"
            debugName="settings-version-card"
            onPress={() => tapFirmwareVersion(m)}
          >
            <Show when={s.diagnosticsUnlocked}>
              <Badge
                text="Perceus Diagnostics Ready · 0 Module Let"
                tone="info"
                debugName="diag-unlocked-badge"
              />
            </Show>
          </Card>
        </View>
      </Scroll>

      <Button
        label="Home"
        variant="ghost"
        debugName="btn-settings-home"
        onPress={() => navigateBack(m)}
      />
    </View>
  );
}
