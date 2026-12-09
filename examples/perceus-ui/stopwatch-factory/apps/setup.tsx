/** @jsxImportSource perceus-ui */
/**
 * Setup (`apps/stopwatch-factory/SetupView.tsx`).
 *
 * Scrollable menu of device settings (brightness, volume, button feedback,
 * Wi-Fi), time and date pickers, and the "Version: V0.5" entry that opens
 * the factory BSOD Easter egg.
 */

import { Scroll, Text, View, tx, type Draft, type Focus } from "perceus-ui";
import { clamp, pad2, wrap } from "../format";
import { click, type Model, type SetupScreen, type SetupState } from "../model";
import { sendBoardRequest } from "../pak_bridge.plain";
import { goHome } from "../system";
import { OkButton, ScreenTitle, Stepper, ToggleRow } from "../widgets";

export const enterSetup = tx((m: Draft<Model>) => {
  m.setup.screen = "menu";
  m.setup.draft = {
    hour: m.clock.hour,
    minute: m.clock.minute,
    month: m.clock.month,
    day: m.clock.day,
  };
});

export const openSetupScreen = tx((m: Draft<Model>, screen: SetupScreen) => {
  click(m, "B");
  m.setup.screen = screen;
  if (screen === "bsod") {
    m.setup.bsodPct = 0;
  }
});

export const backToMenu = tx((m: Draft<Model>) => {
  click(m, "A");
  m.setup.screen = "menu";
});

export const adjustBrightness = tx((m: Draft<Model>, delta: number) => {
  m.settings.brightness = clamp(m.settings.brightness + delta, 10, 100);
  sendBoardRequest(`brightness ${m.settings.brightness}`);
});

export const adjustVolume = tx((m: Draft<Model>, delta: number) => {
  m.settings.volume = clamp(m.settings.volume + delta, 0, 100);
  sendBoardRequest(`volume ${m.settings.volume}`);
});

export const toggleButtonSfx = tx((m: Draft<Model>) => {
  m.settings.buttonSfx = !m.settings.buttonSfx;
  sendBoardRequest(`button_sfx ${m.settings.buttonSfx ? 1 : 0}`);
});

export const toggleButtonVibrate = tx((m: Draft<Model>) => {
  m.settings.buttonVibrate = !m.settings.buttonVibrate;
  sendBoardRequest(`button_vibrate ${m.settings.buttonVibrate ? 1 : 0}`);
});

export const toggleWifi = tx((m: Draft<Model>) => {
  m.settings.wifi = !m.settings.wifi;
  sendBoardRequest(`wifi ${m.settings.wifi ? 1 : 0}`);
});

export const adjustTimeDraft = tx((s: Draft<SetupState>, dHour: number, dMinute: number) => {
  s.draft.hour = wrap(s.draft.hour, dHour, 24);
  s.draft.minute = wrap(s.draft.minute, dMinute, 60);
});

export const applyTime = tx((m: Draft<Model>) => {
  click(m, "B");
  m.clock.hour = m.setup.draft.hour;
  m.clock.minute = m.setup.draft.minute;
  m.clock.second = 0;
  sendBoardRequest(`set_time ${m.clock.hour} ${m.clock.minute} 0`);
  m.setup.screen = "menu";
});

/** Months wrap within `1..12`, days within `1..31`. */
export const adjustDateDraft = tx((s: Draft<SetupState>, dMonth: number, dDay: number) => {
  s.draft.month = wrap(s.draft.month - 1, dMonth, 12) + 1;
  s.draft.day = wrap(s.draft.day - 1, dDay, 31) + 1;
});

export const applyDate = tx((m: Draft<Model>) => {
  click(m, "B");
  m.clock.month = m.setup.draft.month;
  m.clock.day = m.setup.draft.day;
  sendBoardRequest(`set_date ${m.clock.year} ${m.clock.month} ${m.clock.day}`);
  m.setup.screen = "menu";
});

// ---------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------

function SectionTitle(props: { text: string }) {
  return <Text class="text-2xl font-bold text-white">{props.text}</Text>;
}

function MenuEntry(props: { label: string; onPress: () => void }) {
  return (
    <View
      class="w-[374px] h-[84px] shrink-0 rounded-[42px] bg-[#4C4C4C] flex items-center justify-center"
      focusable
      onPress={props.onPress}
    >
      <Text class="text-2xl text-white">{props.label}</Text>
    </View>
  );
}

function MenuScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <Scroll
      class="absolute left-0 top-0 w-[466px] h-[466px] flex flex-col items-start"
      direction="vertical"
      viewportHeight={466}
      contentHeight={960}
    >
      <View class="w-[466px] h-[960px] shrink-0 flex flex-col items-center pt-[36px] pb-[70px] gap-3">
        <SectionTitle text="Device" />
        <MenuEntry label="Brightness" onPress={() => openSetupScreen(m, "brightness")} />
        <MenuEntry label="Volume" onPress={() => openSetupScreen(m, "volume")} />
        <MenuEntry label="Button" onPress={() => openSetupScreen(m, "buttons")} />
        <MenuEntry label="Wi-Fi" onPress={() => openSetupScreen(m, "wifi")} />

        <SectionTitle text="Time & Date" />
        <MenuEntry label="Set Time" onPress={() => openSetupScreen(m, "time")} />
        <MenuEntry label="Set Date" onPress={() => openSetupScreen(m, "date")} />

        <SectionTitle text="Firmware" />
        <MenuEntry label="Version: V0.5" onPress={() => openSetupScreen(m, "bsod")} />

        <View
          class="w-[180px] h-[52px] shrink-0 rounded-[26px] bg-[#262626] flex items-center justify-center"
          focusable
          onPress={() => goHome(m)}
        >
          <Text class="text-lg text-[#CBD5E1]">Home</Text>
        </View>
      </View>
    </Scroll>
  );
}

function StepKey(props: { label: string; onPress: () => void }) {
  return (
    <View
      class="w-[120px] h-[56px] rounded-[28px] bg-[#4C4C4C] flex items-center justify-center"
      focusable
      onPress={props.onPress}
    >
      <Text class="text-2xl font-bold text-white">{props.label}</Text>
    </View>
  );
}

/** A percentage with a 374 px bar and -10% / +10% keys. */
function LevelScreen(props: {
  percent: number;
  /** Bar fill in pixels, `0..374`. */
  fill: number;
  onStep: (delta: number) => void;
  onDone: () => void;
}) {
  return (
    <>
      <View class="absolute left-0 top-[68px] w-[466px] h-[64px] flex items-center justify-center">
        <Text class="text-4xl text-white">{`${props.percent}%`}</Text>
      </View>
      <View class="absolute left-[46px] top-[170px] w-[374px] h-[24px] rounded-[12px] bg-[#343434]">
        <View
          class="absolute left-0 top-0 h-[24px] rounded-[12px] bg-[#4AD78C]"
          style={{ width: props.fill }}
        />
      </View>
      <View class="absolute left-[76px] top-[232px] w-[314px] h-[64px] flex flex-row items-center justify-between">
        <StepKey label="-10%" onPress={() => props.onStep(-10)} />
        <StepKey label="+10%" onPress={() => props.onStep(10)} />
      </View>
      <OkButton onPress={props.onDone} />
    </>
  );
}

function ButtonsScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <>
      <ToggleRow
        top={88}
        label="Button SFX"
        on={m.settings.buttonSfx}
        onToggle={() => toggleButtonSfx(m)}
      />
      <ToggleRow
        top={196}
        label="Vibration"
        on={m.settings.buttonVibrate}
        onToggle={() => toggleButtonVibrate(m)}
      />
      <OkButton onPress={() => backToMenu(m)} />
    </>
  );
}

function WifiScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <>
      <ScreenTitle top={56} text="Wi-Fi" />
      <ToggleRow top={118} label="Wi-Fi Radio" on={m.settings.wifi} onToggle={() => toggleWifi(m)} />
      <View class="absolute left-[53px] top-[230px] w-[360px] h-[60px] flex items-center justify-center">
        <Text class="text-xl text-center text-[#D0D0D0]">
          {m.settings.wifi ? "Wi-Fi Enabled" : "Wi-Fi Disabled"}
        </Text>
      </View>
      <OkButton onPress={() => backToMenu(m)} />
    </>
  );
}

function TimeScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <>
      <ScreenTitle top={60} text="Set Time" />
      <Stepper
        column="left"
        value={pad2(m.setup.draft.hour)}
        onIncrement={() => adjustTimeDraft(m.setup, 1, 0)}
        onDecrement={() => adjustTimeDraft(m.setup, -1, 0)}
      />
      <Stepper
        column="right"
        value={pad2(m.setup.draft.minute)}
        onIncrement={() => adjustTimeDraft(m.setup, 0, 1)}
        onDecrement={() => adjustTimeDraft(m.setup, 0, -1)}
      />
      <OkButton onPress={() => applyTime(m)} />
    </>
  );
}

function DateScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <>
      <ScreenTitle top={60} text="Set Date" />
      <Stepper
        column="left"
        value={pad2(m.setup.draft.month)}
        onIncrement={() => adjustDateDraft(m.setup, 1, 0)}
        onDecrement={() => adjustDateDraft(m.setup, -1, 0)}
      />
      <Stepper
        column="right"
        value={pad2(m.setup.draft.day)}
        onIncrement={() => adjustDateDraft(m.setup, 0, 1)}
        onDecrement={() => adjustDateDraft(m.setup, 0, -1)}
      />
      <OkButton onPress={() => applyDate(m)} />
    </>
  );
}

function BsodScreen(props: { percent: number; onDismiss: () => void }) {
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-[#0078D7]"
      focusable
      onPress={props.onDismiss}
    >
      <Text class="absolute left-[82px] top-[88px] w-[120px] h-[72px] text-4xl text-white">
        {":("}
      </Text>
      <Text class="absolute left-[82px] top-[196px] w-[320px] h-[84px] text-sm text-white">
        {"Your StopWatch ran into a problem and\nneeds to restart. We're just collecting\nsome error info, then we'll restart."}
      </Text>
      <Text class="absolute left-[82px] top-[292px] w-[300px] h-[24px] text-sm text-white">
        {`${props.percent}% complete`}
      </Text>
      <Text class="absolute left-[82px] top-[336px] w-[320px] h-[36px] text-2xs text-white">
        {"Stop code: I_DONT_REALLY_KNOW"}
      </Text>
    </View>
  );
}

function CurrentScreen(props: { m: Focus<Model> }) {
  const { m } = props;
  switch (m.setup.screen) {
    case "menu":
      return <MenuScreen m={m} />;
    case "brightness":
      return (
        <LevelScreen
          percent={m.settings.brightness}
          fill={clamp(Math.floor(((m.settings.brightness - 10) * 374) / 90), 0, 374)}
          onStep={(delta) => adjustBrightness(m, delta)}
          onDone={() => backToMenu(m)}
        />
      );
    case "volume":
      return (
        <LevelScreen
          percent={m.settings.volume}
          fill={clamp(Math.floor((m.settings.volume * 374) / 100), 0, 374)}
          onStep={(delta) => adjustVolume(m, delta)}
          onDone={() => backToMenu(m)}
        />
      );
    case "buttons":
      return <ButtonsScreen m={m} />;
    case "wifi":
      return <WifiScreen m={m} />;
    case "time":
      return <TimeScreen m={m} />;
    case "date":
      return <DateScreen m={m} />;
    case "bsod":
      return <BsodScreen percent={m.setup.bsodPct} onDismiss={() => backToMenu(m)} />;
  }
}

export function SetupPage(props: { m: Focus<Model> }) {
  const { m } = props;
  return (
    <View
      class="absolute left-0 top-0 w-[466px] h-[466px] bg-black overflow-hidden"
      debugName="factory-setup"
      onSwipe={(dir) => {
        if (dir === "up" && m.setup.screen === "menu") goHome(m);
      }}
    >
      <CurrentScreen m={m} />
    </View>
  );
}
