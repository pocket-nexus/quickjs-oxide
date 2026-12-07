// Tutorial 03: Settings Tabs & Modal Dialog (Component Composition)
// Concepts covered:
// - Reusable container components (`<Card>`, `<Modal>`) using zero-VNode `<Slot />`
// - Declarative tab routing with `<Switch>` / `<Match>`
// - Sliced sub-components (`Focus<ProfileSlice>`, `Focus<NotifySlice>`) with `$focus(...)`
// - Automatic O(1) `DirtyPathMask` subtree skipping (editing Notifications never re-runs Profile!)

import {
  $focus,
  $tx,
  Draft,
  Focus,
  Match,
  Show,
  Slot,
  Switch,
  Text,
  View,
  bindTx,
  createTreeMockHost,
  defineTx,
  mountElmApp,
  tw,
} from "../../src/index";
import { assertEq, pressText, pressTextPrefix } from "./_harness";

export type SettingsTab = "profile" | "notifications" | "billing";

export interface ProfileSlice {
  displayName: string;
  role: string;
}

export interface NotifySlice {
  emailAlerts: boolean;
  pushAlerts: boolean;
  weeklyDigest: boolean;
}

export interface SettingsState {
  tab: SettingsTab;
  confirmResetOpen: boolean;
  savedCount: number;
  profile: ProfileSlice;
  notify: NotifySlice;
}

let profileRenders: number = 0;
let notifyRenders: number = 0;

// Reusable container component with `<Slot />` (compiled to zero-VNode region descriptors)
function Card(p: { title: string; subtitle: string }) {
  return (
    <View class="rounded-[10] bg-[#1e293b] p-3 flex-col gap-2">
      <Text class="text-sm text-[#f8fafc]">{p.title}</Text>
      <Text class="text-xs text-[#94a3b8]">{p.subtitle}</Text>
      <Slot />
    </View>
  );
}

// Reusable Modal overlay with `<Slot />`
function Modal(p: { open: boolean; title: string }) {
  return (
    <Show when={p.open}>
      <View class="absolute inset-0 w-[440] h-[320] bg-[#020617] flex items-center justify-center">
        <View class="w-[300] rounded-[12] bg-[#1e293b] p-4 flex-col gap-3 border border-[#38bdf8]">
          <Text class="text-base text-[#f8fafc]">{p.title}</Text>
          <Slot />
        </View>
      </View>
    </Show>
  );
}

// Sub-component 1: only knows about `Focus<ProfileSlice>`
function ProfilePanel(profile: Focus<ProfileSlice>) {
  profileRenders = profileRenders + 1;
  return (
    <Card title="Profile" subtitle="Public identity shown to teammates">
      <Text class="text-sm text-[#e2e8f0]">{`Name: ${profile.displayName}`}</Text>
      <Text class="text-xs text-[#94a3b8]">{`Role: ${profile.role}`}</Text>
      <View
        class="w-[150] h-[30] rounded-[6] bg-[#2563eb] flex items-center justify-center"
        onPress={$tx(profile, (d) => {
          d.role = d.role === "Engineer" ? "Staff Engineer" : "Engineer";
        })}
      >
        <Text class="text-xs text-[#ffffff]">Toggle Role</Text>
      </View>
    </Card>
  );
}

// Sub-component 2: only knows about `Focus<NotifySlice>`
function NotifyPanel(notify: Focus<NotifySlice>) {
  notifyRenders = notifyRenders + 1;
  return (
    <Card title="Notifications" subtitle="Choose which alerts wake you up">
      <View
        class={tw("h-[30] px-3 rounded-[6] flex items-center", notify.emailAlerts ? "bg-[#065f46]" : "bg-[#334155]")}
        onPress={$tx(notify, (d) => {
          d.emailAlerts = !d.emailAlerts;
        })}
      >
        <Text class="text-xs text-[#ffffff]">{`Email Alerts: ${notify.emailAlerts ? "ON" : "OFF"}`}</Text>
      </View>
      <View
        class={tw("h-[30] px-3 rounded-[6] flex items-center", notify.pushAlerts ? "bg-[#065f46]" : "bg-[#334155]")}
        onPress={$tx(notify, (d) => {
          d.pushAlerts = !d.pushAlerts;
        })}
      >
        <Text class="text-xs text-[#ffffff]">{`Push Alerts: ${notify.pushAlerts ? "ON" : "OFF"}`}</Text>
      </View>
    </Card>
  );
}

export const switchTabTx = defineTx((d: Draft<SettingsState>, tab: SettingsTab) => {
  d.tab = tab;
});

export const resetDefaultsTx = defineTx((d: Draft<SettingsState>) => {
  const s = d as SettingsState;
  return {
    ...s,
    confirmResetOpen: false,
    profile: { displayName: "Ada Lovelace", role: "Engineer" },
    notify: { emailAlerts: true, pushAlerts: false, weeklyDigest: true },
  };
});

export function SettingsApp(s: Focus<SettingsState>) {
  return (
    <View class="w-[440] h-[320] bg-[#0f172a] p-4 flex-col gap-3">
      {/* Top tab bar */}
      <View class="flex-row gap-2">
        <View
          class={tw("px-3 py-1 rounded-[6]", s.tab === "profile" ? "bg-[#0ea5e9]" : "bg-[#1e293b]")}
          onPress={bindTx(s, switchTabTx, "profile")}
        >
          <Text class="text-xs text-[#ffffff]">Profile</Text>
        </View>
        <View
          class={tw("px-3 py-1 rounded-[6]", s.tab === "notifications" ? "bg-[#0ea5e9]" : "bg-[#1e293b]")}
          onPress={bindTx(s, switchTabTx, "notifications")}
        >
          <Text class="text-xs text-[#ffffff]">Notifications</Text>
        </View>
        <View
          class={tw("px-3 py-1 rounded-[6]", s.tab === "billing" ? "bg-[#0ea5e9]" : "bg-[#1e293b]")}
          onPress={bindTx(s, switchTabTx, "billing")}
        >
          <Text class="text-xs text-[#ffffff]">Billing</Text>
        </View>
      </View>

      {/* Active tab content via <Switch>/<Match> */}
      <Switch keepAlive={true}>
        <Match when={s.tab === "profile"}>
          <ProfilePanel profile={$focus(s.profile)} />
        </Match>
        <Match when={s.tab === "notifications"}>
          <NotifyPanel notify={$focus(s.notify)} />
        </Match>
        <Match>
          <Card title="Billing" subtitle="Plan & invoice summary">
            <Text class="text-xs text-[#cbd5e1]">Current Plan: Oxide Pro · $0/mo (Local)</Text>
          </Card>
        </Match>
      </Switch>

      {/* Footer action that opens a confirmation Modal */}
      <View class="flex-row gap-2">
        <View
          class="px-3 py-1 rounded-[6] bg-[#7f1d1d]"
          onPress={$tx(s, (d) => {
            d.confirmResetOpen = true;
          })}
        >
          <Text class="text-xs text-[#fecaca]">Reset to Defaults</Text>
        </View>
      </View>

      {/* Modal using <Slot /> for custom body & actions */}
      <Modal open={s.confirmResetOpen} title="Reset all settings?">
        <Text class="text-xs text-[#cbd5e1]">This will restore your profile and alerts.</Text>
        <View class="flex-row gap-2">
          <View
            class="px-3 py-1 rounded-[6] bg-[#dc2626]"
            onPress={bindTx(s, resetDefaultsTx)}
          >
            <Text class="text-xs text-[#ffffff]">Confirm</Text>
          </View>
          <View
            class="px-3 py-1 rounded-[6] bg-[#334155]"
            onPress={$tx(s, (d) => {
              d.confirmResetOpen = false;
            })}
          >
            <Text class="text-xs text-[#e2e8f0]">Cancel</Text>
          </View>
        </View>
      </Modal>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Headless CLI demo run
// ---------------------------------------------------------------------------

export function runTabsAndModalDemo(): string {
  profileRenders = 0;
  notifyRenders = 0;

  const host = createTreeMockHost(false);
  const app = mountElmApp<SettingsState>({
    init: () => ({
      tab: "profile",
      confirmResetOpen: false,
      savedCount: 0,
      profile: { displayName: "Ada Lovelace", role: "Engineer" },
      notify: { emailAlerts: true, pushAlerts: false, weeklyDigest: true },
    }),
    view: SettingsApp,
    host,
  });

  assertEq(profileRenders, 1, "profile rendered once on mount");
  assertEq(notifyRenders, 0, "inactive notifications tab not rendered yet");

  pressText(app, host, "Toggle Role");
  assertEq(app.peekState().profile.role, "Staff Engineer", "profile role toggled");

  pressText(app, host, "Notifications");
  assertEq(app.peekState().tab, "notifications", "switched to notifications tab");
  const profileRunsBeforeNotifyEdit = profileRenders;

  pressTextPrefix(app, host, "Push Alerts:");
  assertEq(app.peekState().notify.pushAlerts, true, "push alerts enabled");
  assertEq(profileRenders, profileRunsBeforeNotifyEdit, "ProfilePanel skipped while editing NotifySlice");

  pressText(app, host, "Reset to Defaults");
  assertEq(app.peekState().confirmResetOpen, true, "confirmation modal opened");

  pressText(app, host, "Confirm");
  assertEq(app.peekState().confirmResetOpen, false, "confirmation modal closed after reset");
  assertEq(app.peekState().profile.role, "Engineer", "profile role restored to default");
  assertEq(app.peekState().notify.pushAlerts, false, "push alerts restored to default");

  app.dispose();
  return "03_TABS_AND_MODAL_OK";
}

const out = runTabsAndModalDemo();
if (typeof print === "function") print(out);
out;
