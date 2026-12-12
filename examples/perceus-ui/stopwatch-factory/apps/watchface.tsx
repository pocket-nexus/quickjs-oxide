/** @jsxImportSource perceus-ui */
/**
 * Watch Face (`apps/stopwatch-factory/WatchFace.tsx`).
 *
 * Four faces, switched with swipe left/right or KEYA/KEYB; a tap cycles the
 * classic face's detail level or the digital faces' colour theme:
 *   - classic: `#1B1B1B` dial with the factory PNG hands, weekday and day pill
 *   - flow:    three rounded HH / MM / SS tiles and the date
 *   - big:     stacked HH / MM
 *   - simple:  minimalist HH:MM and the date
 */

import { Image, Show, Text, View, tx, type Draft, type Focus, type Sub } from "perceus-ui";
import { pad2, wrap } from "../format";
import {
  CLASSIC_DETAILS,
  WATCH_FACES,
  WATCH_THEME_COUNT,
  WEEKDAY_NAMES,
  click,
  type Clock,
  type Model,
} from "../model";
import { goHome } from "../system";

export const cycleFace = tx((m: Draft<Model>, delta: number) => {
  click(m, delta < 0 ? "A" : "B");
  const i = WATCH_FACES.indexOf(m.watch.face);
  m.watch.face = WATCH_FACES[wrap(i, delta, WATCH_FACES.length)]!;
});

export function subscribeWatchFace(m: Focus<Model>, sub: Sub) {
  sub.button("A", () => cycleFace(m, -1));
  sub.button("B", () => cycleFace(m, 1));
}

/** Tap: more or less detail on the classic face, next colour theme on the others. */
export const tapFace = tx((m: Draft<Model>) => {
  click(m, "A");
  if (m.watch.face === "classic") {
    const i = CLASSIC_DETAILS.indexOf(m.watch.classicDetail);
    m.watch.classicDetail = CLASSIC_DETAILS[wrap(i, 1, CLASSIC_DETAILS.length)]!;
  } else {
    m.watch.theme = wrap(m.watch.theme, 1, WATCH_THEME_COUNT);
  }
});

function weekdayName(c: Focus<Clock>): string {
  return WEEKDAY_NAMES[c.weekday % 7] ?? "WED";
}

function dateLine(c: Focus<Clock>): string {
  return `${c.year}-${pad2(c.month)}-${pad2(c.day)} ${weekdayName(c)}`;
}

/** Large digits in the theme's accent colour. */
function AccentDigits(props: { theme: number; text: string }) {
  const { theme } = props;
  return (
    <Text
      class={
        theme === 1
          ? "text-4xl text-[#7AC4F5]"
          : theme === 2
            ? "text-4xl text-[#4AD78C]"
            : theme === 3
              ? "text-4xl text-[#F4CA63]"
              : theme === 4
                ? "text-4xl text-[#D194EA]"
                : theme === 5
                  ? "text-4xl text-[#FF77A0]"
                  : "text-4xl text-white"
      }
    >
      {props.text}
    </Text>
  );
}

/** One 100x132 tile of the Number Flow face. */
function FlowTile(props: { theme: number; x: number; text: string; muted: boolean }) {
  const { theme } = props;
  return (
    <View
      class={
        theme === 1
          ? "absolute left-0 top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#183B5E]"
          : theme === 2
            ? "absolute left-0 top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1A452C]"
            : theme === 3
              ? "absolute left-0 top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#4A3310]"
              : theme === 4
                ? "absolute left-0 top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#422252]"
                : theme === 5
                  ? "absolute left-0 top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#511D35]"
                  : "absolute left-0 top-[145px] w-[100px] h-[132px] rounded-[42px] flex items-center justify-center bg-[#1C1C1E]"
      }
      style={{ translateX: props.x }}
    >
      {props.muted ? (
        <Text class="text-4xl text-[#94A3B8]">{props.text}</Text>
      ) : (
        <AccentDigits theme={theme} text={props.text} />
      )}
    </View>
  );
}

/** A full-width centred text row. */
function CenteredLine(props: {
  top: number;
  height: number;
  text: string;
  tone: "grey" | "slate" | "caption";
}) {
  return (
    <View
      class="absolute left-0 top-0 w-[466px] flex items-center justify-center"
      style={{ translateY: props.top, height: props.height }}
    >
      <Text
        class={
          props.tone === "grey"
            ? "text-xl text-[#A0A0A0]"
            : props.tone === "slate"
              ? "text-xl text-[#94A3B8]"
              : "text-lg text-[#94A3B8]"
        }
      >
        {props.text}
      </Text>
    </View>
  );
}

function ClassicFace(props: { m: Focus<Model> }) {
  const { m } = props;
  const c = m.clock;
  const detail = m.watch.classicDetail;

  // PNG hands point at 3 o'clock; subtract 90 deg so 0 is 12 o'clock.
  const secondAngle = c.second * 6 - 90;
  const minuteAngle = (c.minute + c.second / 60) * 6 - 90;
  const hourAngle = ((c.hour % 12) + c.minute / 60) * 30 - 90;
  const toRad = Math.PI / 180;
  const hr = hourAngle * toRad;
  const min = minuteAngle * toRad;
  const sec = secondAngle * toRad;

  return (
    <>
      <Show when={detail === "dial"}>
        <View class="absolute left-[54px] top-[54px] w-[358px] h-[358px] rounded-full bg-[#1B1B1B]" />
      </Show>

      <Show when={detail !== "hands"}>
        <View class="absolute left-[231px] top-[24px] w-[4px] h-[28px] bg-[#6E6E6E]" />
        <View class="absolute left-[231px] top-[414px] w-[4px] h-[28px] bg-[#6E6E6E]" />
        <View class="absolute left-[24px] top-[231px] w-[28px] h-[4px] bg-[#6E6E6E]" />
        <View class="absolute left-[414px] top-[231px] w-[28px] h-[4px] bg-[#6E6E6E]" />
      </Show>

      <Show when={detail === "dial"}>
        <View class="absolute left-0 top-[318px] w-[466px] h-[34px] flex items-center justify-center">
          <Text class="text-2xl font-bold text-[#BFBFBF]">
            {`${pad2(c.hour)}:${pad2(c.minute)}:${pad2(c.second)}`}
          </Text>
        </View>
        <View class="absolute left-0 top-[356px] w-[466px] h-[28px] flex items-center justify-center">
          <Text class="text-xl text-[#717171]">{weekdayName(c)}</Text>
        </View>
        <View class="absolute left-[334px] top-[216px] w-[48px] h-[34px] rounded-full bg-[#101010] flex items-center justify-center">
          <Text class="text-xl text-[#8B8B8B]">{pad2(c.day)}</Text>
        </View>
      </Show>

      {/* Translations move each PNG's centre so its pivot stays on (233, 233). */}
      <View
        class="absolute left-[169px] top-[225px] w-[128px] h-[16px]"
        style={{
          translateX: 52 * Math.cos(hr) - Math.sin(hr),
          translateY: 52 * Math.sin(hr) + Math.cos(hr),
          rotate: hourAngle,
        }}
      >
        <Image class="w-[128px] h-[16px]" src="images/classic_hour_hand.png" />
      </View>
      <View
        class="absolute left-[105px] top-[229px] w-[256px] h-[8px]"
        style={{ translateX: 109 * Math.cos(min), translateY: 109 * Math.sin(min), rotate: minuteAngle }}
      >
        <Image class="w-[256px] h-[8px]" src="images/classic_minute_hand.png" />
      </View>
      <View
        class="absolute left-[105px] top-[225px] w-[256px] h-[16px]"
        style={{
          translateX: 99 * Math.cos(sec) - Math.sin(sec),
          translateY: 99 * Math.sin(sec) + Math.cos(sec),
          rotate: secondAngle,
        }}
      >
        <Image class="w-[256px] h-[16px]" src="images/classic_second_hand.png" />
      </View>
    </>
  );
}

function FlowFace(props: { m: Focus<Model> }) {
  const { m } = props;
  const c = m.clock;
  const theme = m.watch.theme;
  return (
    <>
      <FlowTile theme={theme} x={66} text={pad2(c.hour)} muted={false} />
      <FlowTile theme={theme} x={183} text={pad2(c.minute)} muted={false} />
      <FlowTile theme={theme} x={300} text={pad2(c.second)} muted={true} />
      <CenteredLine top={300} height={30} tone="grey" text={dateLine(c)} />
    </>
  );
}

function BigFace(props: { m: Focus<Model> }) {
  const { m } = props;
  const c = m.clock;
  return (
    <>
      <View class="absolute left-0 top-[105px] w-[466px] h-[110px] flex items-center justify-center">
        <AccentDigits theme={m.watch.theme} text={pad2(c.hour)} />
      </View>
      <View class="absolute left-0 top-[215px] w-[466px] h-[110px] flex items-center justify-center">
        <Text class="text-4xl text-white">{pad2(c.minute)}</Text>
      </View>
      <CenteredLine
        top={345}
        height={28}
        tone="caption"
        text={`${pad2(c.second)}s · ${weekdayName(c)}`}
      />
    </>
  );
}

function SimpleFace(props: { m: Focus<Model> }) {
  const { m } = props;
  const c = m.clock;
  return (
    <>
      <View class="absolute left-0 top-[168px] w-[466px] h-[80px] flex items-center justify-center">
        <AccentDigits theme={m.watch.theme} text={`${pad2(c.hour)}:${pad2(c.minute)}`} />
      </View>
      <CenteredLine top={260} height={30} tone="slate" text={dateLine(c)} />
    </>
  );
}

function CurrentFace(props: { m: Focus<Model> }) {
  const { m } = props;
  switch (m.watch.face) {
    case "classic":
      return <ClassicFace m={m} />;
    case "flow":
      return <FlowFace m={m} />;
    case "big":
      return <BigFace m={m} />;
    case "simple":
      return <SimpleFace m={m} />;
  }
}

export function WatchFacePage(props: { m: Focus<Model> }) {
  const { m } = props;
  // The classic face is always black; digital faces tint the background with their theme.
  const theme = m.watch.face === "classic" ? 0 : m.watch.theme;
  return (
    <View
      class={
        theme === 1
          ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#10253A]"
          : theme === 2
            ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#112A1C]"
            : theme === 3
              ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#2E2009]"
              : theme === 4
                ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#2A1533]"
                : theme === 5
                  ? "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-[#311321]"
                  : "absolute left-0 top-0 w-[466px] h-[466px] overflow-hidden bg-black"
      }
      focusable
      debugName="factory-watchface"
      onPress={() => tapFace(m)}
      onLongPress={() => goHome(m)}
      onSwipe={(dir) => {
        if (dir === "left") cycleFace(m, 1);
        else if (dir === "right") cycleFace(m, -1);
        else if (dir === "up") goHome(m);
      }}
    >
      <CurrentFace m={m} />
    </View>
  );
}
