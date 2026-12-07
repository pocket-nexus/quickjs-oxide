// Tutorial 05: Debounced Async Search
// Concepts covered:
// - `AsyncData<T>` state machine (`idle` | `loading` | `ready` | `error`) with `<Switch>/<Match>`
// - Declarative 300ms input debounce via `sub.timeout("debounce:" + s.query, 300, ...)`
// - Race-free async fetching via `sub.task(...)`: changing `deps` auto-aborts stale requests
//   through `AbortSignal` so out-of-order responses can never overwrite newer results!

import {
  $focus,
  $tx,
  AsyncData,
  Draft,
  Focus,
  For,
  Match,
  Result,
  SubBuilder,
  Switch,
  Text,
  View,
  bindTx,
  createTreeMockHost,
  defineTx,
  mountElmApp,
} from "../../src/index";
import { assertEq, pressText } from "./_harness";

export interface SearchHit {
  id: number;
  title: string;
  category: string;
}

export interface SearchState {
  query: string;
  committedQuery: string;
  results: AsyncData<SearchHit[], string>;
}

// Simulated async search API that honors `AbortSignal`
interface PendingRequest {
  query: string;
  aborted: boolean;
  resolveWith: (hits: SearchHit[]) => void;
  rejectWith: (reason: string) => void;
}

const pendingRequests: PendingRequest[] = [];
let abortedRequestCount: number = 0;

function mockSearchApi(query: string, signal: AbortSignal): Promise<SearchHit[]> {
  return new Promise<SearchHit[]>((resolve, reject) => {
    const entry: PendingRequest = {
      query,
      aborted: false,
      resolveWith: (hits: SearchHit[]) => resolve(hits),
      rejectWith: (reason: string) => reject(reason),
    };
    signal.addEventListener("abort", () => {
      entry.aborted = true;
      abortedRequestCount = abortedRequestCount + 1;
    });
    pendingRequests.push(entry);
  });
}

// Pure transitions
export const setQueryTx = defineTx((d: Draft<SearchState>, nextQuery: string) => {
  const s = d as SearchState;
  const trimmed = nextQuery.trim();
  if (trimmed.length === 0) {
    return {
      ...s,
      query: "",
      committedQuery: "",
      results: { status: "idle" },
    };
  }
  return { ...s, query: nextQuery };
});

export const commitQueryTx = defineTx((d: Draft<SearchState>) => {
  const s = d as SearchState;
  const trimmed = s.query.trim();
  if (trimmed.length === 0) {
    return { ...s, committedQuery: "", results: { status: "idle" } };
  }
  return {
    ...s,
    committedQuery: trimmed,
    results: { status: "loading" },
  };
});

export const onSearchResultTx = defineTx(
  (d: Draft<SearchState>, res: Result<SearchHit[], unknown>) => {
    const s = d as SearchState;
    if (res.ok) {
      return {
        ...s,
        results: { status: "ready", data: res.value },
      };
    }
    return {
      ...s,
      results: { status: "error", error: String(res.error) },
    };
  }
);

// Declarative debounce + auto-aborting async task (zero race conditions!)
export function searchSubscriptions(s: Focus<SearchState>, sub: SubBuilder): void {
  const trimmed = s.query.trim();
  if (trimmed.length > 0 && trimmed !== s.committedQuery) {
    sub.timeout("debounce:" + trimmed, 300, bindTx(s, commitQueryTx));
  }

  if (s.committedQuery.length > 0) {
    sub.task<string, SearchHit[]>(
      "search-api",
      s.committedQuery,
      mockSearchApi,
      bindTx(s, onSearchResultTx)
    );
  }
}

export function SearchApp(s: Focus<SearchState>) {
  const status = s.results.status;

  return (
    <View class="w-[440] h-[340] bg-[#0f172a] p-4 flex-col gap-3">
      <Text class="text-base text-[#f8fafc]">Perceus-UI Tutorial 05 · Async Search</Text>

      {/* Search bar preview + preset query triggers */}
      <View class="h-[34] px-3 rounded-[8] bg-[#1e293b] flex-row items-center justify-between">
        <Text class="text-xs text-[#e2e8f0]">
          {s.query.length > 0 ? `Query: ${s.query}` : "Type a query..."}
        </Text>
        <View
          class="px-2 py-1 rounded-[4] bg-[#334155]"
          onPress={$tx(s, (d) => {
            d.query = "";
            d.committedQuery = "";
            d.results = { status: "idle" };
          })}
        >
          <Text class="text-xs text-[#cbd5e1]">Clear</Text>
        </View>
      </View>

      <View class="flex-row gap-2">
        <View
          class="px-3 py-1 rounded-[6] bg-[#2563eb]"
          onPress={bindTx(s, setQueryTx, "per")}
        >
          <Text class="text-xs text-[#ffffff]">Type "per"</Text>
        </View>
        <View
          class="px-3 py-1 rounded-[6] bg-[#2563eb]"
          onPress={bindTx(s, setQueryTx, "perceus")}
        >
          <Text class="text-xs text-[#ffffff]">Type "perceus"</Text>
        </View>
        <View
          class="px-3 py-1 rounded-[6] bg-[#7f1d1d]"
          onPress={bindTx(s, setQueryTx, "error-case")}
        >
          <Text class="text-xs text-[#fecaca]">Trigger Error</Text>
        </View>
      </View>

      {/* Four-state AsyncData rendering */}
      <Switch>
        <Match when={status === "idle"}>
          <View class="p-4 rounded-[8] bg-[#1e293b]">
            <Text class="text-xs text-[#94a3b8]">Enter a keyword to search docs.</Text>
          </View>
        </Match>

        <Match when={status === "loading"}>
          <View class="p-4 rounded-[8] bg-[#1e293b]">
            <Text class="text-xs text-[#38bdf8]">{`Searching for "${s.committedQuery}"...`}</Text>
          </View>
        </Match>

        <Match when={status === "error"}>
          <View class="p-4 rounded-[8] bg-[#7f1d1d]">
            <Text class="text-xs text-[#fecaca]">
              {s.results.status === "error" ? `Error: ${s.results.error}` : ""}
            </Text>
          </View>
        </Match>

        <Match>
          <View class="flex-col gap-2">
            <For
              each={$focus(s.results.status === "ready" ? s.results.data : [])}
              key={(hit: SearchHit) => hit.id}
            >
              {(hit: Focus<SearchHit>) => (
                <View class="px-3 py-2 rounded-[6] bg-[#1e293b] flex-row justify-between">
                  <Text class="text-xs text-[#f8fafc]">{hit.title}</Text>
                  <Text class="text-xs text-[#38bdf8]">{hit.category}</Text>
                </View>
              )}
            </For>
          </View>
        </Match>
      </Switch>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Headless CLI demo run (verifies debounce + stale request abort)
// ---------------------------------------------------------------------------

export function runAsyncSearchDemo(): string {
  pendingRequests.length = 0;
  abortedRequestCount = 0;

  const host = createTreeMockHost(false);
  const app = mountElmApp<SearchState>({
    init: () => ({
      query: "",
      committedQuery: "",
      results: { status: "idle" },
    }),
    view: SearchApp,
    subscriptions: searchSubscriptions,
    host,
  });

  // 1. User types "per" -> before 300ms debounce fires, no request is sent
  pressText(app, host, 'Type "per"');
  app.tick(150);
  assertEq(pendingRequests.length, 0, "debounce held request before 300ms");

  // 2. Debounce expires at 350ms -> fires request #1 ("per")
  app.tick(350);
  assertEq(app.peekState().results.status, "loading", "entered loading state");
  assertEq(pendingRequests.length, 1, "first search request started");
  assertEq(pendingRequests[0].query, "per", "request #1 query is 'per'");

  // 3. Before request #1 finishes, user types "perceus" and 300ms passes:
  //    `sub.task` automatically aborts request #1 and launches request #2!
  pressText(app, host, 'Type "perceus"');
  app.tick(700);
  assertEq(abortedRequestCount, 1, "stale request #1 was auto-aborted via AbortSignal");
  assertEq(pendingRequests[0].aborted, true, "request #1 signal marked aborted");
  assertEq(pendingRequests.length, 2, "request #2 started for 'perceus'");
  assertEq(pendingRequests[1].query, "perceus", "request #2 query is 'perceus'");

  // 4. Even if request #1 resolves late, SubManager ignores aborted task results;
  //    request #2 resolves cleanly into `ready` state.
  pendingRequests[0].resolveWith([{ id: 99, title: "Stale Hit", category: "old" }]);
  pendingRequests[1].resolveWith([
    { id: 1, title: "Perceus-UI v4 Guide", category: "docs" },
    { id: 2, title: "Focus & $tx Reference", category: "api" },
  ]);

  Promise.resolve().then(() => {
    app.flush(720);
    const st = app.peekState();
    assertEq(st.results.status, "ready", "resolved into ready state");
    if (st.results.status === "ready") {
      assertEq(st.results.data.length, 2, "rendered 2 fresh hits (ignored stale hit)");
      assertEq(st.results.data[0].title, "Perceus-UI v4 Guide", "first hit matches fresh query");
    }

    pressText(app, host, "Clear");
    assertEq(app.peekState().results.status, "idle", "clear reset back to idle");
    app.dispose();
    if (typeof print === "function") print("05_ASYNC_SEARCH_OK");
  });

  return "05_ASYNC_SEARCH_SCHEDULED";
}

runAsyncSearchDemo();
