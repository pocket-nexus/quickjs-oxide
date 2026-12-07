// Root Application Shell (`Tab5App`) for M5Stack Tab5 Factory (Perceus-UI v4 Composable FBIP Elm).

import { Focus, Match, Switch, View } from "../../src/index";
import { LauncherHud, StartupScreen } from "./launcher";
import { Tab5State, bindViewWindowsSnapshot } from "./state";
import { ToastOverlay, WindowsLayer } from "./windows";

export function Tab5App(s: Focus<Tab5State>) {
  bindViewWindowsSnapshot(s.windows);
  return (
    <View class="w-full h-full overflow-hidden bg-white">
      <Switch keepAlive={false}>
        <Match when={s.hud.screen === 0}>
          <StartupScreen s={s} />
        </Match>
        <Match>
          <View class="absolute left-0 top-0 w-[640] h-[360]">
            <LauncherHud s={s} />
            <WindowsLayer s={s} />
            <ToastOverlay />
          </View>
        </Match>
      </Switch>
    </View>
  );
}
