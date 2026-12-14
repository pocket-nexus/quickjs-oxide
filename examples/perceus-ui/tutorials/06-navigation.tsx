/** @jsxImportSource perceus-ui */
/**
 * Tutorial 06: Declarative Stack Navigation (`perceus-ui/nav`)
 *
 * Demonstrates `Nav<Route>` in the linear model, discriminated-union route narrowing
 * (`home`, `detail`, `settings`), `<Stack keepAlive={2}>` preserving `local` transient
 * state on `home` when visiting `detail`, and hardware `"Back"` key subscription.
 */

import {
  For,
  Show,
  Text,
  View,
  defineApp,
  find,
  local,
  tx,
  type Draft,
  type Focus,
  type Sub,
} from "perceus-ui";
import { Badge, Button, Card, ListItem, Toggle } from "perceus-ui/kit";
import {
  Stack,
  canPop,
  createNav,
  pop,
  push,
  resetTo,
  type Nav,
} from "perceus-ui/nav";

export type Route =
  | { page: "home" }
  | { page: "detail"; id: number }
  | { page: "settings" };

export interface CatalogItem {
  id: number;
  name: string;
  category: string;
  starred: boolean;
}

export interface NavTutorialModel {
  nav: Nav<Route>;
  compactMode: boolean;
  items: CatalogItem[];
}

export const init = (): NavTutorialModel => ({
  nav: createNav<Route>({ page: "home" }),
  compactMode: false,
  items: [
    { id: 1, name: "Chronograph Dial", category: "Watchface", starred: true },
    { id: 2, name: "Interval Trainer", category: "Workout", starred: false },
    { id: 3, name: "IMU Bubble Level", category: "Sensor", starred: true },
  ],
});

export const openDetail = tx((m: Draft<NavTutorialModel>, id: number) => {
  push(m.nav, { page: "detail", id });
});

export const openSettings = tx((m: Draft<NavTutorialModel>) => {
  push(m.nav, { page: "settings" });
});

export const goBack = tx((m: Draft<NavTutorialModel>) => {
  pop(m.nav);
});

export const goHome = tx((m: Draft<NavTutorialModel>) => {
  resetTo(m.nav, { page: "home" });
});

export const toggleStar = tx((item: Draft<CatalogItem>) => {
  item.starred = !item.starred;
});

export const setCompactMode = tx((m: Draft<NavTutorialModel>, compact: boolean) => {
  m.compactMode = compact;
});

function subscriptions(m: Focus<NavTutorialModel>, sub: Sub) {
  if (canPop(m.nav)) {
    sub.button("Back", () => goBack(m));
  }
}

function HomePage(props: { m: Focus<NavTutorialModel> }) {
  const { m } = props;
  // Kept alive across `openDetail` -> `goBack` thanks to `<Stack keepAlive={2}>`!
  const ui = local({ showStarredOnly: false });

  return (
    <View class="flex-col gap-3">
      <View class="flex-row items-center justify-between">
        <Text class="text-lg font-bold text-white">App Catalog</Text>
        <View class="flex-row gap-2">
          <Button
            label={ui.showStarredOnly ? "Starred*" : "All Items"}
            variant="secondary"
            debugName="btn-toggle-filter"
            onPress={() => {
              ui.showStarredOnly = !ui.showStarredOnly;
            }}
          />
          <Button
            label="Settings"
            variant="secondary"
            debugName="btn-open-settings"
            onPress={() => openSettings(m)}
          />
        </View>
      </View>

      <View class="flex-col gap-2">
        <For
          each={m.items}
          key={(it) => it.id}
          where={(it) => !ui.showStarredOnly || it.starred}
        >
          {(item) => (
            <ListItem
              title={item.name}
              subtitle={m.compactMode ? undefined : item.category}
              trailing={
                <Badge
                  text={item.starred ? "Starred" : "Open"}
                  tone={item.starred ? "warn" : "default"}
                />
              }
              debugName={`catalog-item-${item.id}`}
              onPress={() => openDetail(m, item.id)}
            />
          )}
        </For>
      </View>
    </View>
  );
}

function DetailPage(props: { m: Focus<NavTutorialModel>; id: number }) {
  const found = find(props.m.items, (it) => it.id === props.id);
  return (
    <View class="flex-col gap-3">
      <Show
        when={found}
        fallback={<Text class="text-sm text-[#94a3b8]">Item not found</Text>}
      >
        {(item) => (
          <Card
            title={item.name}
            subtitle={`Category: ${item.category}`}
            headerRight={
              <Badge
                text={item.starred ? "★ Starred" : "☆ Standard"}
                tone={item.starred ? "warn" : "info"}
              />
            }
          >
            <View class="flex-row gap-2">
              <Button
                label={item.starred ? "Unstar" : "Star Item"}
                debugName="btn-toggle-star"
                onPress={() => toggleStar(item)}
              />
              <Button
                label="Settings"
                variant="secondary"
                debugName="btn-detail-settings"
                onPress={() => openSettings(props.m)}
              />
              <Button
                label="Back"
                variant="ghost"
                debugName="btn-back"
                onPress={() => goBack(props.m)}
              />
            </View>
          </Card>
        )}
      </Show>
    </View>
  );
}

function SettingsPage(props: { m: Focus<NavTutorialModel> }) {
  return (
    <Card title="Catalog Settings">
      <Toggle
        label="Compact List Rows"
        checked={props.m.compactMode}
        debugName="toggle-compact"
        onChange={(v) => setCompactMode(props.m, v)}
      />
      <View class="flex-row gap-2">
        <Button
          label="Back"
          variant="secondary"
          debugName="btn-settings-back"
          onPress={() => goBack(props.m)}
        />
        <Button
          label="Home Root"
          variant="primary"
          debugName="btn-reset-home"
          onPress={() => goHome(props.m)}
        />
      </View>
    </Card>
  );
}

function PageRouter(props: { m: Focus<NavTutorialModel>; route: Focus<Route> }) {
  const { m, route } = props;
  switch (route.page) {
    case "home":
      return <HomePage m={m} />;
    case "detail":
      return <DetailPage m={m} id={route.id} />;
    case "settings":
      return <SettingsPage m={m} />;
  }
}

function NavAppView(m: Focus<NavTutorialModel>) {
  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <Stack nav={m.nav} keepAlive={2}>
        {(route) => <PageRouter m={m} route={route} />}
      </Stack>
    </View>
  );
}

export default defineApp({
  init,
  view: NavAppView,
  subscriptions,
});
