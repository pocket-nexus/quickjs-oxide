/** @jsxImportSource perceus-ui */
/**
 * Cross-Framework Benchmark Workload: Hero Dashboard
 *
 * Interactive device dashboard with KPI cards, live metric updates,
 * theme contrast toggle, power profile controls, and quick actions.
 */

import {
  For,
  Text,
  View,
  cx,
  defineApp,
  sum,
  tx,
  type Draft,
  type Focus,
  type Sub,
} from "perceus-ui";
import { Badge, Button, Card, Progress, Slider, Toggle } from "perceus-ui/kit";

export type PowerMode = "eco" | "balanced" | "turbo";

export interface ServiceMetric {
  id: number;
  name: string;
  loadPct: number;
  online: boolean;
}

export interface HeroModel {
  highContrast: boolean;
  liveFeed: boolean;
  powerMode: PowerMode;
  fps: number;
  heapKb: number;
  batteryPct: number;
  targetLoad: number;
  ticks: number;
  services: ServiceMetric[];
}

export const init = (): HeroModel => ({
  highContrast: false,
  liveFeed: true,
  powerMode: "balanced",
  fps: 60,
  heapKb: 148,
  batteryPct: 92,
  targetLoad: 65,
  ticks: 0,
  services: [
    { id: 1, name: "Scene Compositor", loadPct: 28, online: true },
    { id: 2, name: "Perceus Planner", loadPct: 14, online: true },
    { id: 3, name: "BLE Telemetry", loadPct: 36, online: true },
    { id: 4, name: "Audio DSP", loadPct: 22, online: false },
  ],
});

export const toggleTheme = tx((m: Draft<HeroModel>) => {
  m.highContrast = !m.highContrast;
});

export const setLiveFeed = tx((m: Draft<HeroModel>, active: boolean) => {
  m.liveFeed = active;
});

export const setPowerMode = tx((m: Draft<HeroModel>, mode: PowerMode) => {
  m.powerMode = mode;
  m.fps = mode === "eco" ? 30 : 60;
});

export const setTargetLoad = tx((m: Draft<HeroModel>, val: number) => {
  m.targetLoad = val;
});

export const toggleService = tx((svc: Draft<ServiceMetric>) => {
  svc.online = !svc.online;
});

export const pulseMetrics = tx((m: Draft<HeroModel>) => {
  m.ticks += 1;
  const wave = ((m.ticks * 7) % 13) - 6;
  const modeBonus = m.powerMode === "turbo" ? 12 : m.powerMode === "eco" ? -10 : 0;
  m.heapKb = 144 + ((m.ticks * 3) % 16);

  for (let i = 0; i < m.services.length; i++) {
    const s = m.services[i]!;
    if (s.online) {
      const base = Math.round(m.targetLoad * 0.45) + i * 7 + wave + modeBonus;
      s.loadPct = Math.max(5, Math.min(99, base));
    } else {
      s.loadPct = 0;
    }
  }
});

function subscriptions(m: Focus<HeroModel>, sub: Sub) {
  if (m.liveFeed) {
    sub.every(250, () => pulseMetrics(m));
  }
}

function PowerModeButton(props: {
  label: string;
  mode: PowerMode;
  current: PowerMode;
  onSelect: (mode: PowerMode) => void;
}) {
  return (
    <Button
      label={props.label}
      variant={props.current === props.mode ? "primary" : "secondary"}
      debugName={`mode-${props.mode}`}
      onPress={() => props.onSelect(props.mode)}
    />
  );
}

function ServiceRow(props: { svc: Focus<ServiceMetric> }) {
  const { svc } = props;
  return (
    <View
      class="px-3 py-2 rounded-lg bg-[#0f172a] flex-row items-center justify-between"
      debugName={`service-row-${svc.id}`}
      onPress={() => toggleService(svc)}
    >
      <Text class="text-sm font-bold text-white">{svc.name}</Text>
      <Badge
        text={svc.online ? `${svc.loadPct}%` : "OFFLINE"}
        tone={svc.online ? "success" : "default"}
      />
    </View>
  );
}

function HeroDashboardView(m: Focus<HeroModel>) {
  const totalLoad = sum(m.services, (s) => (s.online ? s.loadPct : 0));
  const avgLoad = Math.round(totalLoad / Math.max(1, m.services.length));

  return (
    <View
      class={cx(
        "w-full h-full p-4 flex-col gap-3",
        m.highContrast ? "bg-black" : "bg-[#020617]",
      )}
    >
      <View class="flex-row items-center justify-between">
        <View class="flex-col">
          <Text class="text-lg font-bold text-white">Oxide Hero Console</Text>
          <Text class="text-xs text-[#94a3b8]">{`Tick #${m.ticks} · ${m.fps} FPS · ${m.heapKb} KB`}</Text>
        </View>
        <View class="flex-row items-center gap-2">
          <Badge text={`${m.batteryPct}% BAT`} tone="success" />
          <Button
            label={m.highContrast ? "Standard" : "Contrast"}
            variant="secondary"
            debugName="hero-theme-btn"
            onPress={() => toggleTheme(m)}
          />
        </View>
      </View>

      <View class="flex-row gap-2">
        <Card
          title="System Load"
          subtitle={`Mode: ${m.powerMode}`}
          tone={avgLoad > 75 ? "warn" : "info"}
          class="grow"
        >
          <Text class="text-2xl font-bold text-white" debugName="hero-avg-load">
            {`${avgLoad}%`}
          </Text>
          <Progress value={avgLoad} max={100} width={160} />
        </Card>

        <Card title="Power Profile" class="grow">
          <View class="flex-row gap-1.5">
            <PowerModeButton
              label="Eco"
              mode="eco"
              current={m.powerMode}
              onSelect={(mode) => setPowerMode(m, mode)}
            />
            <PowerModeButton
              label="Bal"
              mode="balanced"
              current={m.powerMode}
              onSelect={(mode) => setPowerMode(m, mode)}
            />
            <PowerModeButton
              label="Turbo"
              mode="turbo"
              current={m.powerMode}
              onSelect={(mode) => setPowerMode(m, mode)}
            />
          </View>
          <Toggle
            label="Live Telemetry"
            checked={m.liveFeed}
            debugName="hero-live-toggle"
            onChange={(on) => setLiveFeed(m, on)}
          />
        </Card>
      </View>

      <Slider
        label="Target Utilization"
        value={m.targetLoad}
        min={10}
        max={100}
        step={5}
        showValue
        debugName="hero-load-slider"
        onChange={(v) => setTargetLoad(m, v)}
      />

      <View class="flex-col gap-1.5">
        <For each={m.services} key={(s) => s.id}>
          {(svc) => <ServiceRow svc={svc} />}
        </For>
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: HeroDashboardView,
  subscriptions,
});
