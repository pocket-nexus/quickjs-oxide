/** @jsxImportSource perceus-ui */
/**
 * IMU (`apps/stopwatch-factory/ImuView.tsx`).
 *
 * `#FFB333` tilt ball with a white cross, a fixed 289 px centre cross, a
 * `#CBFFB1` orbit dot at radius 214 pointing along the tilt, and live XYZ
 * readouts. The model keeps only the accelerometer reading and the orbit
 * direction; ball size and position are derived in the view.
 */

import { Show, Text, View, tx, type Draft, type Focus, type Sub } from "perceus-ui";
import { clamp, formatSignedG } from "../format";
import { click, type Model } from "../model";
import { hwAx, hwAy, hwAz, pollBoardBridge } from "../pak_bridge";
import { goHome } from "../system";

const ORBIT_RADIUS = 214;

export const toggleImuLabels = tx((m: Draft<Model>) => {
  click(m, "A");
  m.imu.showLabels = !m.imu.showLabels;
});

export const sampleImu = tx((m: Draft<Model>) => {
  pollBoardBridge();
  const imu = m.imu;
  const x = hwAx();
  const y = hwAy();
  const z = hwAz();
  imu.accel.x = x;
  imu.accel.y = y;
  imu.accel.z = z;
  const mag = Math.sqrt(x * x + y * y);
  if (mag > 0.04) {
    imu.orbitX = Math.round((x / mag) * ORBIT_RADIUS);
    imu.orbitY = Math.round((-y / mag) * ORBIT_RADIUS);
  }
});

export function subscribeImu(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => goHome(m));
  sub.button("B", () => goHome(m));
  sub.frame(() => sampleImu(m));
}

export function ImuPage(props: { m: Focus<Model> }) {
  const { m } = props;
  // The ball grows as the device faces up and slides with the tilt, up to 140 px.
  const size = Math.round(clamp(80 + (m.imu.accel.z - 1) * 32, 46, 120));
  const half = Math.floor(size / 2);
  const ballX = Math.round(233 - half + clamp(m.imu.accel.x * 140, -140, 140));
  const ballY = Math.round(233 - half + clamp(-m.imu.accel.y * 140, -140, 140));
  const cx = ballX + half;
  const cy = ballY + half;

  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      focusable
      debugName="factory-imu"
      onPress={() => toggleImuLabels(m)}
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      <View
        class="absolute left-0 top-0 rounded-[60px] bg-[#FFB333]"
        style={{ translateX: ballX, translateY: ballY, width: size, height: size }}
      />

      <Show when={m.imu.showLabels}>
        <View
          class="absolute left-[224px] top-[224px] w-[18px] h-[18px] rounded-full bg-[#CBFFB1]"
          style={{ translateX: m.imu.orbitX, translateY: m.imu.orbitY }}
        />
      </Show>

      <View
        class="absolute left-[-18px] top-[-1px] w-[36px] h-[2px] rounded-[1px] bg-white"
        style={{ translateX: cx, translateY: cy }}
      />
      <View
        class="absolute left-[-1px] top-[-18px] w-[2px] h-[36px] rounded-[1px] bg-white"
        style={{ translateX: cx, translateY: cy }}
      />

      <View class="absolute left-[89px] top-[232px] w-[289px] h-[2px] bg-white" />
      <View class="absolute left-[232px] top-[89px] w-[2px] h-[289px] bg-white" />

      <Show when={m.imu.showLabels}>
        <Text class="absolute left-[244px] top-[94px] w-[110px] h-[22px] text-base text-[#CBFFB1]">
          {`X ${formatSignedG(m.imu.accel.x)}`}
        </Text>
        <Text class="absolute left-[96px] top-[241px] w-[110px] h-[22px] text-base text-[#CBFFB1]">
          {`Y ${formatSignedG(m.imu.accel.y)}`}
        </Text>
        <Text class="absolute left-[244px] top-[352px] w-[110px] h-[22px] text-base text-[#CBFFB1]">
          {`Z ${formatSignedG(m.imu.accel.z)}`}
        </Text>
      </Show>
    </View>
  );
}
