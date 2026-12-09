/** @jsxImportSource perceus-ui */
/**
 * Shared Factory Widgets for StopWatch (466x466 round AMOLED).
 *
 * Pixel-faithful colors and dimensions from `apps/stopwatch-factory/`:
 *   - StatusBar: `#EDF4FF` pill (158x65, rounded-27), tap to dismiss immediately
 *   - Dialog: 404x202 `#2B2B2B` rounded-58 with solid `#EA5858` / `#4AD78C` / `#515151` buttons
 *   - OkButton: 374x130 `#4AD78C` green confirm pill
 *   - FactoryToggle: 80x44 `#53BD65` / `#3A3A3A` switch
 *   - MenuItem: 374x119 `#4C4C4C` rounded-60 pill
 *   - TopClock: centered HH:MM readout at top of circular panel
 */

import { Image, Show, Text, View } from "perceus-ui";

export function StatusBar(props: {
  level: number;
  charging: boolean;
  onTap: () => void;
}) {
  const fillW = Math.max(0, Math.min(26, Math.floor((props.level * 26) / 100)));
  return (
    <View
      class="absolute left-[154px] top-0 w-[158px] h-[65px] rounded-[27px] bg-[#EDF4FF]"
      style={{ translateY: -12 }}
      focusable
      debugName="factory-status-bar"
      onPress={props.onTap}
    >
      <View class="absolute left-[46px] top-[34px] w-[30px] h-[14px] rounded-[4px] bg-[#EDF4FF] border-[2px] border-[#385179] p-[1px]">
        <View
          class={
            props.charging
              ? "h-[8px] rounded-[3px] bg-[#19C25F]"
              : "h-[8px] rounded-[3px] bg-[#385179]"
          }
          style={{ width: fillW }}
        />
      </View>
      <View class="absolute left-[76px] top-[38px] w-[4px] h-[6px] rounded-[2px] bg-[#385179]" />
      <Show when={props.charging}>
        <Image
          class="absolute left-[53px] top-[32px] w-[16px] h-[16px]"
          src="images/icon_bat_lightning.png"
        />
      </Show>
      <Text class="absolute left-[88px] top-[30px] w-[54px] h-[22px] text-base text-[#385179]">
        {`${props.level}%`}
      </Text>
    </View>
  );
}

export function TopClock(props: {
  timeText: string;
  tintBlue: boolean;
  onTap?: () => void;
}) {
  return (
    <View
      class="absolute left-[163px] top-[8px] w-[140px] h-[34px] flex items-center justify-center"
      focusable={props.onTap !== undefined}
      onPress={props.onTap}
    >
      <Text
        class={
          props.tintBlue
            ? "text-xl text-[#93C5FD]"
            : "text-xl text-white"
        }
      >
        {props.timeText}
      </Text>
    </View>
  );
}

export function FactoryDialog(props: {
  question: string;
  confirm: string;
  danger: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  return (
    <View class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#00000099]">
      <View class="absolute left-[31px] top-[132px] w-[404px] h-[202px] rounded-[58px] bg-[#2B2B2B] border-[3px] border-[#6A6A6A]">
        <Text class="absolute left-[36px] top-[38px] w-[332px] h-[36px] text-2xl font-bold text-white text-center">
          {props.question}
        </Text>
        <View
          class={
            props.danger
              ? "absolute left-[36px] top-[106px] w-[148px] h-[63px] rounded-[32px] bg-[#EA5858] items-center justify-center"
              : "absolute left-[36px] top-[106px] w-[148px] h-[63px] rounded-[32px] bg-[#4AD78C] items-center justify-center"
          }
          focusable
          onPress={props.onConfirm}
        >
          <Text
            class={
              props.danger
                ? "text-2xl text-white"
                : "text-2xl text-[#0F5831]"
            }
          >
            {props.confirm}
          </Text>
        </View>
        <View
          class="absolute left-[220px] top-[106px] w-[148px] h-[63px] rounded-[32px] bg-[#515151] flex items-center justify-center"
          focusable
          onPress={props.onCancel}
        >
          <Text class="text-2xl text-white">Cancel</Text>
        </View>
      </View>
    </View>
  );
}

export function OkButton(props: { label: string; onPress: () => void }) {
  return (
    <View
      class="absolute left-[46px] top-[343px] w-[374px] h-[130px] rounded-[77px] bg-[#4AD78C] flex items-center justify-center"
      focusable
      onPress={props.onPress}
    >
      <Text class="text-2xl font-bold text-[#0F5831]">{props.label}</Text>
    </View>
  );
}

export function FactoryToggle(props: {
  left: number;
  top: number;
  on: boolean;
  onToggle: () => void;
}) {
  return (
    <View
      class={
        props.on
          ? "absolute left-0 top-0 w-[80px] h-[44px] rounded-[22px] bg-[#53BD65]"
          : "absolute left-0 top-0 w-[80px] h-[44px] rounded-[22px] bg-[#3A3A3A]"
      }
      style={{ translateX: props.left, translateY: props.top }}
      focusable
      onPress={props.onToggle}
    >
      <View
        class={
          props.on
            ? "absolute left-[40px] top-[4px] w-[36px] h-[36px] rounded-full bg-white"
            : "absolute left-[4px] top-[4px] w-[36px] h-[36px] rounded-full bg-white"
        }
      />
    </View>
  );
}

export function MenuItem(props: {
  top: number;
  label: string;
  onPress: () => void;
}) {
  return (
    <View
      class="absolute left-[46px] top-0 w-[374px] h-[86px] rounded-[43px] bg-[#4C4C4C] flex items-center justify-center"
      style={{ translateY: props.top }}
      focusable
      onPress={props.onPress}
    >
      <Text class="text-2xl text-white">{props.label}</Text>
    </View>
  );
}

export function PageDot(props: { x: number; selected: boolean }) {
  return (
    <View
      class="absolute left-0 top-[426px] w-[14px] h-[14px] flex items-center justify-center"
      style={{ translateX: props.x }}
    >
      <View
        class={
          props.selected
            ? "w-[14px] h-[14px] rounded-full bg-white"
            : "w-[8px] h-[8px] rounded-full bg-white opacity-50"
        }
      />
    </View>
  );
}
