// Tutorial 02: Todo App (TodoMVC-style)
// Concepts covered:
// - Keyed lists with `<For each={$focus(s.items)} key={...}>` and row-level `Focus<TodoItem>`
// - Zero-closure inline `$tx(item, ...)` that updates a list item without knowing its index
// - Variable-length immutable array helpers (`txArrayPush`, `txArraySplice`)
// - Filter tabs (`all` / `active` / `completed`) + `<Show fallback>` empty state
// - O(1) Perceus CoW Undo/Redo via `createHistory<TodoState>()`
// - Headless pure reducer unit testing via `runTxPure`

import {
  $focus,
  $tx,
  Draft,
  Focus,
  For,
  Show,
  Text,
  View,
  bindTx,
  createHistory,
  createTreeMockHost,
  defineTx,
  mountElmApp,
  runTxPure,
  tw,
  txArrayPush,
  txArraySplice,
} from "../../src/index";
import { assertEq, hasText, pressText } from "./_harness";

export type TodoFilter = "all" | "active" | "completed";

export interface TodoItem {
  id: number;
  title: string;
  done: boolean;
}

export interface TodoState {
  nextId: number;
  filter: TodoFilter;
  items: TodoItem[];
}

// Pure transitions
export const addTodoTx = defineTx((d: Draft<TodoState>, title: string) => {
  const s = d as TodoState;
  const trimmed = title.trim();
  if (trimmed.length === 0) return s;
  const nextItems = txArrayPush(s.items, {
    id: s.nextId,
    title: trimmed,
    done: false,
  });
  return {
    ...s,
    nextId: s.nextId + 1,
    items: nextItems,
  };
});

export const removeTodoTx = defineTx((d: Draft<TodoState>, idx: number) => {
  const s = d as TodoState;
  if (idx < 0 || idx >= s.items.length) return s;
  return {
    ...s,
    items: txArraySplice(s.items, idx, 1),
  };
});

export const setFilterTx = defineTx((d: Draft<TodoState>, filter: TodoFilter) => {
  d.filter = filter;
});

export const clearCompletedTx = defineTx((d: Draft<TodoState>) => {
  const s = d as TodoState;
  const kept: TodoItem[] = [];
  for (let i = 0; i < s.items.length; i = i + 1) {
    if (!s.items[i].done) {
      kept.push(s.items[i]);
    }
  }
  return { ...s, items: kept };
});

function countRemaining(items: readonly TodoItem[]): number {
  let n = 0;
  for (let i = 0; i < items.length; i = i + 1) {
    if (!items[i].done) n = n + 1;
  }
  return n;
}

function matchesFilter(done: boolean, filter: TodoFilter): boolean {
  if (filter === "active") return !done;
  if (filter === "completed") return done;
  return true;
}

export function TodoApp(s: Focus<TodoState>) {
  const remaining = countRemaining(s.items);

  return (
    <View class="w-[420] h-[360] bg-[#0f172a] p-4 flex-col gap-3">
      {/* Header */}
      <View class="flex-row items-center justify-between">
        <Text class="text-base text-[#f8fafc]">Perceus Todos</Text>
        <Text class="text-xs text-[#94a3b8]">{`${remaining} left · ${s.items.length} total`}</Text>
      </View>

      {/* Quick-add action bar */}
      <View class="flex-row gap-2">
        <View
          class="px-3 py-1 rounded-[6] bg-[#2563eb]"
          onPress={bindTx(s, addTodoTx, "Write Perceus-UI docs")}
        >
          <Text class="text-xs text-[#ffffff]">+ Add Task</Text>
        </View>
        <View
          class="px-3 py-1 rounded-[6] bg-[#334155]"
          onPress={bindTx(s, clearCompletedTx)}
        >
          <Text class="text-xs text-[#e2e8f0]">Clear Done</Text>
        </View>
      </View>

      {/* Filter pills */}
      <View class="flex-row gap-2">
        <View
          class={tw("px-2 py-1 rounded-[6]", s.filter === "all" ? "bg-[#0ea5e9]" : "bg-[#1e293b]")}
          onPress={bindTx(s, setFilterTx, "all")}
        >
          <Text class="text-xs text-[#ffffff]">All</Text>
        </View>
        <View
          class={tw("px-2 py-1 rounded-[6]", s.filter === "active" ? "bg-[#0ea5e9]" : "bg-[#1e293b]")}
          onPress={bindTx(s, setFilterTx, "active")}
        >
          <Text class="text-xs text-[#ffffff]">Active</Text>
        </View>
        <View
          class={tw("px-2 py-1 rounded-[6]", s.filter === "completed" ? "bg-[#0ea5e9]" : "bg-[#1e293b]")}
          onPress={bindTx(s, setFilterTx, "completed")}
        >
          <Text class="text-xs text-[#ffffff]">Completed</Text>
        </View>
      </View>

      {/* Todo list with <Show fallback> empty state */}
      <Show
        when={s.items.length > 0}
        fallback={
          <View class="py-6 items-center justify-center bg-[#1e293b] rounded-[8]">
            <Text class="text-sm text-[#64748b]">No tasks yet — click + Add Task</Text>
          </View>
        }
      >
        <View class="flex-col gap-2">
          <For each={$focus(s.items)} key={(item: TodoItem) => item.id}>
            {(item: Focus<TodoItem>, index: number) => (
              <View
                visible={matchesFilter(item.done, s.filter)}
                class={tw(
                  "h-[34] px-3 rounded-[6] flex-row items-center justify-between",
                  item.done ? "bg-[#14532d]" : "bg-[#1e293b]"
                )}
              >
                {/* Row-level $tx(item, ...) mutates this item in place (0 closures!) */}
                <View
                  class="flex-row items-center gap-2"
                  onPress={$tx(item, (d) => {
                    d.done = !d.done;
                  })}
                >
                  <Text class="text-xs text-[#f8fafc]">
                    {`${item.done ? "[x]" : "[ ]"} ${item.title}`}
                  </Text>
                </View>

                <View
                  class="px-2 py-1 rounded-[4] bg-[#7f1d1d]"
                  onPress={bindTx(s, removeTodoTx, index)}
                >
                  <Text class="text-xs text-[#fecaca]">Delete</Text>
                </View>
              </View>
            )}
          </For>
        </View>
      </Show>
    </View>
  );
}

// ---------------------------------------------------------------------------
// Headless CLI demo run
// ---------------------------------------------------------------------------

export function runTodoDemo(): string {
  // 1. Pure unit test without mounting any UI
  const pureInit: TodoState = { nextId: 1, filter: "all", items: [] };
  const added = runTxPure(pureInit, addTodoTx, "  Buy milk  ");
  assertEq(added.state.items.length, 1, "runTxPure adds trimmed todo");
  assertEq(added.state.items[0].title, "Buy milk", "todo title trimmed");

  // 2. Full interactive UI + O(1) CoW Undo/Redo history
  const host = createTreeMockHost(false);
  const history = createHistory<TodoState>(16);
  const app = mountElmApp<TodoState>({
    init: () => ({
      nextId: 3,
      filter: "all",
      items: [
        { id: 1, title: "Learn Focus lenses", done: false },
        { id: 2, title: "Try $tx transitions", done: false },
      ],
    }),
    view: TodoApp,
    host,
  });

  // Toggle item #1 via row-level $tx(item, ...)
  history.checkpoint(app.peekState());
  pressText(app, host, "[ ] Learn Focus lenses");
  assertEq(app.peekState().items[0].done, true, "toggled todo #1");
  assertEq(hasText(host, "[x] Learn Focus lenses"), true, "rendered checked todo #1");

  // Add item #3 via bindTx + txArrayPush
  history.checkpoint(app.peekState());
  pressText(app, host, "+ Add Task");
  assertEq(app.peekState().items.length, 3, "added todo #3");
  assertEq(app.peekState().items[2].id, 3, "new todo got id=3");

  // Filter to completed & clear completed
  pressText(app, host, "Completed");
  assertEq(app.peekState().filter, "completed", "filter switched to completed");
  pressText(app, host, "Clear Done");
  assertEq(app.peekState().items.length, 2, "cleared 1 completed todo");

  // Undo twice via O(1) Perceus CoW snapshots
  app.replaceState(history.undo(app.peekState()));
  assertEq(app.peekState().items.length, 2, "undo restored pre-add snapshot");
  assertEq(app.peekState().items[0].done, true, "undo preserved todo #1 done");

  app.replaceState(history.undo(app.peekState()));
  assertEq(app.peekState().items[0].done, false, "second undo restored initial snapshot");

  // Delete item #2 (the 2nd "Delete" button)
  pressText(app, host, "Delete", 1);
  assertEq(app.peekState().items.length, 1, "deleted todo #2");
  assertEq(app.peekState().items[0].id, 1, "todo #1 remains");

  app.dispose();
  return "02_TODO_APP_OK";
}

const out = runTodoDemo();
if (typeof print === "function") print(out);
out;
