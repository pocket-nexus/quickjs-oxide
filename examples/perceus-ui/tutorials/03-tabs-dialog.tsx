/** @jsxImportSource perceus-ui */
/**
 * Tutorial 03: Tabs, Accordion, Modal Overlay & Component Kit
 *
 * Demonstrates `Tabs` (`keepAlive`), component-local transient state (`Accordion` via `local`),
 * `Modal` / `Portal` overlays with `FocusScope`, and `perceus-ui/kit` controls
 * (`Button`, `Toggle`, `Slider`, `Card`, `Badge`).
 */

import {
  Show,
  Text,
  View,
  defineApp,
  local,
  tx,
  type Draft,
  type Focus,
  type Slot,
} from "perceus-ui";
import { Badge, Button, Card, Modal, Slider, Toggle } from "perceus-ui/kit";
import { Tabs, type TabDefinition } from "perceus-ui/nav";

export type PanelId = "controls" | "faq" | "about";

const PANEL_TABS: readonly TabDefinition<PanelId>[] = [
  { id: "controls", label: "Controls" },
  { id: "faq", label: "FAQ", badge: 2 },
  { id: "about", label: "About" },
];

export interface ControlsModel {
  activeTab: PanelId;
  brightness: number;
  haptics: boolean;
  confirmResetOpen: boolean;
  resetCount: number;
}

export const init = (): ControlsModel => ({
  activeTab: "controls",
  brightness: 75,
  haptics: true,
  confirmResetOpen: false,
  resetCount: 0,
});

export const selectTab = tx((m: Draft<ControlsModel>, tab: PanelId) => {
  m.activeTab = tab;
});

export const setBrightness = tx((m: Draft<ControlsModel>, val: number) => {
  m.brightness = val;
});

export const setHaptics = tx((m: Draft<ControlsModel>, enabled: boolean) => {
  m.haptics = enabled;
});

export const openResetModal = tx((m: Draft<ControlsModel>) => {
  m.confirmResetOpen = true;
});

export const closeResetModal = tx((m: Draft<ControlsModel>) => {
  m.confirmResetOpen = false;
});

export const confirmFactoryReset = tx((m: Draft<ControlsModel>) => {
  m.brightness = 50;
  m.haptics = false;
  m.confirmResetOpen = false;
  m.resetCount += 1;
});

function Accordion(props: { title: string; debugName: string; children: Slot }) {
  const ui = local({ open: false });
  return (
    <View class="rounded-xl bg-[#0f172a] p-3 flex-col gap-2">
      <View
        class="flex-row items-center justify-between"
        focusable
        debugName={props.debugName}
        onPress={() => {
          ui.open = !ui.open;
        }}
      >
        <Text class="text-sm font-bold text-white">{props.title}</Text>
        <Text class="text-xs text-[#94a3b8]">{ui.open ? "Hide" : "Show"}</Text>
      </View>
      <Show when={ui.open}>{props.children}</Show>
    </View>
  );
}

function ControlsTutorialView(m: Focus<ControlsModel>) {
  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <View class="flex-row items-center justify-between">
        <Text class="text-lg font-bold text-white">Device Preferences</Text>
        <Badge
          text={m.haptics ? "Haptics ON" : "Haptics OFF"}
          tone={m.haptics ? "success" : "default"}
        />
      </View>

      <Tabs
        tabs={PANEL_TABS}
        active={m.activeTab}
        keepAlive
        onSelect={(id) => selectTab(m, id)}
      >
        {(tabId) => {
          if (tabId === "controls") {
            return (
              <Card title="Display & Haptics" subtitle="Saved in linear model">
                <Slider
                  label="Brightness"
                  value={m.brightness}
                  min={10}
                  max={100}
                  step={5}
                  showValue
                  debugName="slider-brightness"
                  onChange={(v) => setBrightness(m, v)}
                />
                <Toggle
                  label="Haptic Feedback"
                  checked={m.haptics}
                  debugName="toggle-haptics"
                  onChange={(on) => setHaptics(m, on)}
                />
                <Button
                  label="Reset Defaults"
                  variant="danger"
                  debugName="btn-open-reset"
                  onPress={() => openResetModal(m)}
                />
              </Card>
            );
          }
          if (tabId === "faq") {
            return (
              <View class="flex-col gap-2">
                <Accordion title="Why Perceus-UI?" debugName="acc-why">
                  <Text class="text-xs text-[#cbd5e1]">
                    In-place linear state updates with zero virtual DOM allocation.
                  </Text>
                </Accordion>
                <Accordion title="How does keepAlive work?" debugName="acc-keepalive">
                  <Text class="text-xs text-[#cbd5e1]">
                    Detached branches preserve local transient slots across tab switches.
                  </Text>
                </Accordion>
              </View>
            );
          }
          return (
            <Card title="System Summary" tone="info">
              <Text class="text-xs text-[#cbd5e1]">{`Resets performed: ${m.resetCount}`}</Text>
            </Card>
          );
        }}
      </Tabs>

      <Modal
        open={m.confirmResetOpen}
        title="Confirm Reset"
        debugName="reset-modal"
        onClose={() => closeResetModal(m)}
      >
        <Text class="text-sm text-[#cbd5e1]">
          Restore brightness to 50% and turn off haptic feedback?
        </Text>
        <View class="flex-row justify-end gap-2">
          <Button
            label="Cancel"
            variant="secondary"
            debugName="btn-cancel-reset"
            onPress={() => closeResetModal(m)}
          />
          <Button
            label="Confirm Reset"
            variant="danger"
            debugName="btn-confirm-reset"
            onPress={() => confirmFactoryReset(m)}
          />
        </View>
      </Modal>
    </View>
  );
}

export default defineApp({
  init,
  view: ControlsTutorialView,
});
