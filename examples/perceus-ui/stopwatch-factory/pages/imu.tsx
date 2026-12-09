/** @jsxImportSource perceus-ui */
/**
 * Factory IMU View (`apps/stopwatch-factory/ImuView.tsx` replica).
 * `#FFB333` tilt ball with white cross, fixed 289 px center cross,
 * `#CBFFB1` orbit dot at radius 214, and live XYZ g-force labels.
 */

import { Show, Text, View, type Focus } from "perceus-ui";
import {
  formatSignedG,
  goHome,
  imuToggleLabels,
  type StopwatchFactoryModel,
} from "../model";

export function ImuPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const cx = m.imuBallX + Math.floor(m.imuBallSize / 2);
  const cy = m.imuBallY + Math.floor(m.imuBallSize / 2);

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      focusable
      debugName="factory-imu"
      onPress={() => imuToggleLabels(m)}
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      {/* Tilt Ball */}
      <View
        class="absolute left-0 top-0 rounded-[60px] bg-[#FFB333]"
        style={{
          translateX: m.imuBallX,
          translateY: m.imuBallY,
          width: m.imuBallSize,
          height: m.imuBallSize,
        }}
      />

      {/* Orbit Dot */}
      <Show when={m.imuShowLabels}>
        <View
          class="absolute left-[224px] top-[224px] w-[18px] h-[18px] rounded-full bg-[#CBFFB1]"
          style={{ translateX: m.imuOrbitX, translateY: m.imuOrbitY }}
        />
      </Show>

      {/* Moving Ball Crosshair */}
      <View
        class="absolute left-[-18px] top-[-1px] w-[36px] h-[2px] rounded-[1px] bg-white"
        style={{ translateX: cx, translateY: cy }}
      />
      <View
        class="absolute left-[-1px] top-[-18px] w-[2px] h-[36px] rounded-[1px] bg-white"
        style={{ translateX: cx, translateY: cy }}
      />

      {/* Fixed 289 px Center Cross */}
      <View class="absolute left-[89px] top-[232px] w-[289px] h-[2px] bg-white" />
      <View class="absolute left-[232px] top-[89px] w-[2px] h-[289px] bg-white" />

      {/* Acceleration Labels */}
      <Show when={m.imuShowLabels}>
        <Text class="absolute left-[244px] top-[94px] w-[110px] h-[22px] text-base text-[#CBFFB1]">
          {`X ${formatSignedG(m.imuAx)}`}
        </Text>
        <Text class="absolute left-[96px] top-[241px] w-[110px] h-[22px] text-base text-[#CBFFB1]">
          {`Y ${formatSignedG(m.imuAy)}`}
        </Text>
        <Text class="absolute left-[244px] top-[352px] w-[110px] h-[22px] text-base text-[#CBFFB1]">
          {`Z ${formatSignedG(m.imuAz)}`}
        </Text>
      </Show>
    </View>
  );
}
