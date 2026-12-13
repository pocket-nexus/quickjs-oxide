/** @jsxImportSource perceus-ui */
/**
 * Shared factory widgets for the 466x466 round AMOLED.
 *
 * Colours and dimensions follow `apps/stopwatch-factory/`:
 *   - StatusBar: `#EDF4FF` pill (158x65, rounded-27), tap to dismiss
 *   - FactoryDialog: 404x202 `#2B2B2B` card with `#EA5858` / `#4AD78C` / `#515151` buttons
 *   - OkButton: 374x130 `#4AD78C` confirm pill
 *   - FactoryToggle: 80x44 `#53BD65` / `#3A3A3A` switch
 *   - Stepper: 150x180 `#343434` column with +/- keys around a value
 *   - TopClock: centred `HH:MM` at the top of the dial
 */

import { Image, Show, Text, View } from "perceus-ui";

export function StatusBar(props: { level: number; charging: boolean; onTap: () => void }) {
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

export function TopClock(props: { text: string; tone: "white" | "blue"; onTap: () => void }) {
  return (
    <View
      class="absolute left-[163px] top-[8px] w-[140px] h-[34px] flex items-center justify-center"
      focusable
      onPress={props.onTap}
    >
      <Text class={props.tone === "blue" ? "text-xl text-[#93C5FD]" : "text-xl text-white"}>
        {props.text}
      </Text>
    </View>
  );
}

export function FactoryDialog(props: {
  question: string;
  confirmLabel: string;
  tone: "danger" | "confirm";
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
            props.tone === "danger"
              ? "absolute left-[36px] top-[106px] w-[148px] h-[63px] rounded-[32px] bg-[#EA5858] flex items-center justify-center"
              : "absolute left-[36px] top-[106px] w-[148px] h-[63px] rounded-[32px] bg-[#4AD78C] flex items-center justify-center"
          }
          focusable
          onPress={props.onConfirm}
        >
          <Text class={props.tone === "danger" ? "text-2xl text-white" : "text-2xl text-[#0F5831]"}>
            {props.confirmLabel}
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

export function OkButton(props: { onPress: () => void }) {
  return (
    <View
      class="absolute left-[46px] top-[343px] w-[374px] h-[130px] rounded-[77px] bg-[#4AD78C] flex items-center justify-center"
      focusable
      onPress={props.onPress}
    >
      <Text class="text-2xl font-bold text-[#0F5831]">OK</Text>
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

/** A labelled on/off row, 374x100, as used by the Setup screens. */
export function ToggleRow(props: {
  top: number;
  label: string;
  on: boolean;
  onToggle: () => void;
}) {
  return (
    <View
      class="absolute left-[46px] top-0 w-[374px] h-[100px]"
      style={{ translateY: props.top }}
    >
      <Text class="absolute left-[24px] top-[34px] w-[220px] h-[32px] text-2xl text-white">
        {props.label}
      </Text>
      <FactoryToggle left={262} top={28} on={props.on} onToggle={props.onToggle} />
    </View>
  );
}

/** One of the two +/- value columns of the time pickers. */
export function Stepper(props: {
  column: "left" | "right";
  value: string;
  onIncrement: () => void;
  onDecrement: () => void;
}) {
  return (
    <View
      class={
        props.column === "left"
          ? "absolute left-[66px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3"
          : "absolute left-[250px] top-[128px] w-[150px] h-[180px] rounded-[40px] bg-[#343434] flex flex-col items-center justify-between py-3"
      }
    >
      <View
        class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
        focusable
        onPress={props.onIncrement}
      >
        <Text class="text-2xl font-bold text-white">+</Text>
      </View>
      <Text class="text-4xl text-white">{props.value}</Text>
      <View
        class="w-[110px] h-[44px] rounded-[22px] bg-[#515151] flex items-center justify-center"
        focusable
        onPress={props.onDecrement}
      >
        <Text class="text-2xl font-bold text-white">-</Text>
      </View>
    </View>
  );
}

/** Centred screen title, 34 px tall, at a given distance from the top. */
export function ScreenTitle(props: { top: number; text: string }) {
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[34px] flex items-center justify-center"
      style={{ translateY: props.top }}
    >
      <Text class="text-2xl font-bold text-white">{props.text}</Text>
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
