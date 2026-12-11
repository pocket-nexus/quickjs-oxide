/** @jsxImportSource perceus-ui */
/**
 * Tutorial 05: Asynchronous Ports, `sub.task` Cancellation & `ErrorBoundary`
 *
 * Demonstrates `AsyncData<Hit[]>`, `fx.request`, `sub.task` with automatic
 * cancellation when `restartOn: m.query` changes, discriminated-union
 * `switch (r.status)` type narrowing (`programming-model.md` Section 6.2),
 * and `<ErrorBoundary>`.
 */

import {
  ErrorBoundary,
  For,
  Text,
  TextInput,
  View,
  decode,
  defineApp,
  port,
  request,
  tx,
  type AsyncData,
  type Draft,
  type Focus,
  type Fx,
  type Result,
  type Sub,
} from "perceus-ui";
import { Badge, Button, Card } from "perceus-ui/kit";

export interface SearchHit {
  id: number;
  title: string;
  score: number;
}

export const SearchPort = port("net.search", {
  query: request<[term: string], string>(),
});

export interface SearchModel {
  query: string;
  autoSearch: boolean;
  results: AsyncData<SearchHit[]>;
  simulateCrash: boolean;
}

export const init = (): SearchModel => ({
  query: "",
  autoSearch: true,
  results: { status: "idle" },
  simulateCrash: false,
});

export const setQuery = tx((m: Draft<SearchModel>, q: string) => {
  m.query = q;
  if (q.trim().length === 0) {
    m.results = { status: "idle" };
  } else if (m.autoSearch) {
    m.results = { status: "loading" };
  }
});

export const receiveResults = tx((m: Draft<SearchModel>, r: Result<string>) => {
  if (r.ok) {
    m.results = {
      status: "ready",
      data: decode<SearchHit[]>(r.value),
    };
  } else {
    m.results = {
      status: "error",
      error: r.error,
    };
  }
});

export const runManualSearch = tx((m: Draft<SearchModel>, fx: Fx) => {
  const q = m.query.trim();
  if (q.length === 0) {
    m.results = { status: "idle" };
    return;
  }
  m.results = { status: "loading" };
  fx.request(SearchPort.query(q), (r) => receiveResults(m, r));
});

export const setAutoSearch = tx((m: Draft<SearchModel>, enabled: boolean) => {
  m.autoSearch = enabled;
});

export const triggerViewFault = tx((m: Draft<SearchModel>, crash: boolean) => {
  m.simulateCrash = crash;
});

function subscriptions(m: Focus<SearchModel>, sub: Sub) {
  const trimmed = m.query.trim();
  if (m.autoSearch && trimmed.length > 0) {
    sub.task(SearchPort.query(trimmed), (r) => receiveResults(m, r), {
      restartOn: trimmed,
    });
  }
}

function ResultsPanel(props: { r: Focus<AsyncData<SearchHit[]>>; crash: boolean }) {
  if (props.crash) {
    throw new Error("Simulated ResultsPanel render fault");
  }
  const { r } = props;
  switch (r.status) {
    case "loading":
      return (
        <Card tone="info">
          <Text class="text-sm text-white">Searching...</Text>
        </Card>
      );
    case "ready":
      return (
        <View class="flex-col gap-2">
          <Badge text={`${r.data.length} hits`} tone="success" />
          <For each={r.data} key={(hit) => hit.id}>
            {(hit) => (
              <View class="px-3 py-2 rounded-lg bg-[#1e293b] flex-row justify-between">
                <Text class="text-sm text-white">{hit.title}</Text>
                <Text class="text-xs text-[#94a3b8]">{`Score ${hit.score}`}</Text>
              </View>
            )}
          </For>
        </View>
      );
    case "error":
      return (
        <Card tone="warn">
          <Text class="text-sm text-[#fca5a5]">{`Search failed: ${r.error}`}</Text>
        </Card>
      );
    case "idle":
      return <Text class="text-xs text-[#64748b]">Type a query to search packages</Text>;
  }
}

function AsyncSearchApp(m: Focus<SearchModel>) {
  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <Text class="text-lg font-bold text-white">Package Search</Text>
      <View class="flex-row gap-2">
        <TextInput
          class="grow px-3 py-2 rounded-lg bg-[#0f172a]"
          placeholder="Search Perceus packages..."
          debugName="search-input"
          value={m.query}
          onInput={(v) => setQuery(m, v)}
          onSubmit={() => runManualSearch(m)}
        />
        <Button
          label="Go"
          debugName="btn-search"
          onPress={() => runManualSearch(m)}
        />
      </View>

      <ErrorBoundary
        fallback={(msg) => (
          <Card title="Recovered View Error" tone="warn">
            <Text class="text-xs text-white">{msg}</Text>
            <Button
              label="Restore Results"
              variant="secondary"
              debugName="btn-recover-view"
              onPress={() => triggerViewFault(m, false)}
            />
          </Card>
        )}
      >
        <ResultsPanel r={m.results} crash={m.simulateCrash} />
      </ErrorBoundary>
    </View>
  );
}

export default defineApp({
  init,
  view: AsyncSearchApp,
  subscriptions,
});
