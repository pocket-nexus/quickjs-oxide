/** @jsxImportSource perceus-ui */
/**
 * Factory FluidBox View (`apps/stopwatch-factory/FluidView.tsx` replica).
 * 24 physics particles drawn as 22 px discs in the factory speed colours.
 */

import { Index, View, type Focus } from "perceus-ui";
import {
  fluidLevel,
  fluidX,
  fluidY,
  goHome,
  type StopwatchFactoryModel,
} from "../model";

export function FluidPage(props: { m: Focus<StopwatchFactoryModel> }) {
  const { m } = props;
  const tick = m.fluidTick;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      focusable
      debugName="factory-fluid"
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "up") goHome(m);
      }}
    >
      <Index each={fluidX}>
        {(x, i) => (
          <View
            class={
              tick >= 0 && fluidLevel[i]! === 0
                ? "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-[#0A2DA5]"
                : fluidLevel[i]! === 1
                  ? "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-[#287DEB]"
                  : fluidLevel[i]! === 2
                    ? "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-[#96CDFA]"
                    : "absolute left-0 top-0 w-[22px] h-[22px] rounded-full bg-white"
            }
            style={{ translateX: x, translateY: fluidY[i]! }}
          />
        )}
      </Index>
    </View>
  );
}
