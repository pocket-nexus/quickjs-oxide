/** @jsxImportSource perceus-ui */
/**
 * M5Stack StopWatch Factory — Page 5: BMI270 3-Axis IMU Bubble & 24-Bar Spectrum
 *
 * Subscribes to `ImuPort.samples` only while mounted and renders `imuSpectrum`
 * (`buffer(Float32Array, 24)`) at 60 Hz using `<Index each={imuSpectrum}>`
 * with zero steady-state heap allocation.
 */

import { Index, Text, View, type Focus } from "perceus-ui";
import { Badge, Button } from "perceus-ui/kit";
import {
  calibrateImuZero,
  imuSpectrum,
  navigateBack,
  toggleSensorFreeze,
  type StopwatchFactoryModel,
} from "../model";

export function SensorsPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const s = m.sensors;

  // Clamp bubble displacement inside 96x96 bullseye
  const bubbleX = Math.max(-36, Math.min(36, Math.round(s.ax * 32)));
  const bubbleY = Math.max(-36, Math.min(36, Math.round(s.ay * 32)));

  return (
    <View
      class="w-[466px] h-[466px] rounded-full bg-black p-7 flex-col items-center justify-between"
      debugName="page-sensors"
    >
      {/* Header */}
      <View class="flex-row items-center gap-2">
        <Text class="text-sm font-bold text-[#34d399]">IMU & SPECTRUM</Text>
        <Badge
          text={s.frozen ? "FROZEN" : `LIVE #${s.sampleCount}`}
          tone={s.frozen ? "warn" : "success"}
          debugName="imu-status-badge"
        />
      </View>

      {/* 3-Axis Bubble Level & Tilt Angles */}
      <View class="flex-row items-center gap-4">
        <View
          class="w-24 h-24 rounded-full bg-[#0f172a] items-center justify-center"
          debugName="imu-bullseye"
        >
          <View
            class="w-5 h-5 rounded-full bg-[#34d399]"
            style={{ translateX: bubbleX, translateY: bubbleY }}
            debugName="imu-bubble-dot"
          />
        </View>

        <View class="flex-col gap-1">
          <Text class="text-xs text-white" debugName="imu-axes-readout">
            {`X:${s.ax}g  Y:${s.ay}g  Z:${s.az}g`}
          </Text>
          <Text class="text-xs text-[#38bdf8]" debugName="imu-tilt-readout">
            {`Pitch ${s.pitchDeg}° · Roll ${s.rollDeg}°`}
          </Text>
          <Text class="text-xs text-[#94a3b8]">{`Peak Force: ${s.peakG}g`}</Text>
        </View>
      </View>

      {/* 24-Bar Motion/Audio Spectrum (`buffer(Float32Array, 24)` + `<Index>`) */}
      <View
        class="w-80 h-24 px-2.5 py-2 rounded-[16px] bg-[#0b1120] flex-row items-end justify-between gap-0.5"
        debugName="imu-spectrum-bars"
      >
        <Index each={imuSpectrum}>
          {(heightVal, idx) => {
            const barH = Math.max(4, Math.round(heightVal));
            return (
              <View
                class={
                  idx % 2 === 0
                    ? "w-2.5 rounded-sm bg-[#34d399]"
                    : "w-2.5 rounded-sm bg-[#38bdf8]"
                }
                style={{
                  height: barH,
                  translateY: 72 - barH,
                }}
              />
            );
          }}
        </Index>
      </View>

      {/* Actions (`[A]` Freeze, `[B]` Zero Calibrate, Home) */}
      <View class="flex-row items-center gap-2">
        <Button
          label={s.frozen ? "[A] Resume" : "[A] Freeze"}
          variant="primary"
          debugName="btn-imu-freeze"
          onPress={() => toggleSensorFreeze(m)}
        />
        <Button
          label="[B] Zero"
          variant="secondary"
          debugName="btn-imu-zero"
          onPress={() => calibrateImuZero(m)}
        />
        <Button
          label="Home"
          variant="ghost"
          debugName="btn-imu-back"
          onPress={() => navigateBack(m)}
        />
      </View>
    </View>
  );
}
