/** @jsxImportSource perceus-ui */
/**
 * Tutorial 02: To-Do List with Persistence Port
 *
 * Complete idiomatic implementation of docs/perceus-ui/programming-model.md Section 1 & 10:
 * `TextInput`, `local` draft state, `<Show>`, `<For key where>`, `count`, sub-slice `toggle`,
 * linear `removeWhere`, and `Kv` port persistence via `encode` / `decode`.
 */

import {
  For,
  Show,
  Text,
  TextInput,
  View,
  command,
  count,
  cx,
  decode,
  defineApp,
  encode,
  local,
  port,
  request,
  tx,
  type Draft,
  type Focus,
  type Fx,
  type Result,
} from "perceus-ui";

export const Kv = port("data.kv", {
  put: command<[key: string, value: string]>(),
  get: request<[key: string], string | null>(),
});

export type Filter = "all" | "active" | "done";

export interface Todo {
  id: number;
  title: string;
  done: boolean;
}

export interface TodoModel {
  nextId: number;
  filter: Filter;
  items: Todo[];
  hydrated: boolean;
}

export const init = (): TodoModel => ({
  nextId: 1,
  filter: "all",
  items: [],
  hydrated: false,
});

export const add = tx((m: Draft<TodoModel>, title: string, fx: Fx) => {
  const t = title.trim();
  if (t.length === 0) return;
  m.items.push({ id: m.nextId, title: t, done: false });
  m.nextId += 1;
  fx.send(Kv.put("todos", encode(m.items)));
});

export const toggle = tx((t: Draft<Todo>) => {
  t.done = !t.done;
});

export const remove = tx((m: Draft<TodoModel>, id: number, fx: Fx) => {
  m.items.removeWhere((it) => it.id === id);
  fx.send(Kv.put("todos", encode(m.items)));
});

export const clearCompleted = tx((m: Draft<TodoModel>, fx: Fx) => {
  m.items.removeWhere((it) => it.done);
  fx.send(Kv.put("todos", encode(m.items)));
});

export const setFilter = tx((m: Draft<TodoModel>, f: Filter) => {
  m.filter = f;
});

export const loaded = tx((m: Draft<TodoModel>, r: Result<string | null>) => {
  m.hydrated = true;
  if (r.ok && r.value !== null) {
    const parsed = decode<Todo[]>(r.value);
    m.items.clear();
    let maxId = 0;
    for (let i = 0; i < parsed.length; i++) {
      const it = parsed[i]!;
      m.items.push({ id: it.id, title: it.title, done: it.done });
      if (it.id > maxId) maxId = it.id;
    }
    m.nextId = maxId + 1;
  }
});

export const loadSaved = tx((m: Draft<TodoModel>, fx: Fx) => {
  fx.request(Kv.get("todos"), (r) => loaded(m, r));
});

function Row(props: { item: Focus<Todo>; onRemove: () => void }) {
  const { item } = props;
  return (
    <View
      class={cx(
        "px-3 py-2 rounded-lg flex-row items-center justify-between",
        item.done ? "bg-[#0f172a] opacity-70" : "bg-[#1e293b]",
      )}
      debugName={`todo-row-${item.id}`}
      onPress={() => toggle(item)}
    >
      <Text class={item.done ? "text-sm text-[#64748b]" : "text-sm text-white"}>
        {item.done ? `[x] ${item.title}` : `[ ] ${item.title}`}
      </Text>
      <View
        class="px-2 py-1 rounded bg-[#7f1d1d]"
        debugName={`todo-del-${item.id}`}
        onPress={props.onRemove}
      >
        <Text class="text-xs text-white">Delete</Text>
      </View>
    </View>
  );
}

function TodoApp(m: Focus<TodoModel>) {
  const draft = local({ text: "" });
  const left = count(m.items, (it) => !it.done);
  const doneCount = m.items.length - left;

  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <View class="flex-row items-center justify-between">
        <Text class="text-xl font-bold text-white">{`To do · ${left} left`}</Text>
        <View
          class="px-2 py-1 rounded bg-[#334155]"
          debugName="btn-load-saved"
          onPress={() => loadSaved(m)}
        >
          <Text class="text-xs text-white">Restore</Text>
        </View>
      </View>

      <TextInput
        class="px-3 py-2 rounded-lg bg-[#0f172a]"
        placeholder="What needs to be done?"
        debugName="todo-input"
        value={draft.text}
        onInput={(v) => {
          draft.text = v;
        }}
        onSubmit={() => {
          add(m, draft.text);
          draft.text = "";
        }}
      />

      <View class="flex-row items-center justify-between">
        <View class="flex-row gap-2">
          <View
            class={m.filter === "all" ? "px-2 py-1 rounded bg-[#2563eb]" : "px-2 py-1 rounded bg-[#1e293b]"}
            debugName="filter-all"
            onPress={() => setFilter(m, "all")}
          >
            <Text class="text-xs text-white">All</Text>
          </View>
          <View
            class={m.filter === "active" ? "px-2 py-1 rounded bg-[#2563eb]" : "px-2 py-1 rounded bg-[#1e293b]"}
            debugName="filter-active"
            onPress={() => setFilter(m, "active")}
          >
            <Text class="text-xs text-white">Active</Text>
          </View>
          <View
            class={m.filter === "done" ? "px-2 py-1 rounded bg-[#2563eb]" : "px-2 py-1 rounded bg-[#1e293b]"}
            debugName="filter-done"
            onPress={() => setFilter(m, "done")}
          >
            <Text class="text-xs text-white">Done</Text>
          </View>
        </View>

        <Show when={doneCount > 0}>
          <View
            class="px-2 py-1 rounded bg-[#334155]"
            debugName="btn-clear-done"
            onPress={() => clearCompleted(m)}
          >
            <Text class="text-xs text-white">{`Clear (${doneCount})`}</Text>
          </View>
        </Show>
      </View>

      <Show
        when={m.items.length > 0}
        fallback={<Text class="text-sm text-[#64748b]">Nothing yet</Text>}
      >
        <View class="flex-col gap-2">
          <For
            each={m.items}
            key={(it) => it.id}
            where={(it) => m.filter === "all" || (m.filter === "done") === it.done}
          >
            {(item) => <Row item={item} onRemove={() => remove(m, item.id)} />}
          </For>
        </View>
      </Show>
    </View>
  );
}

export default defineApp({
  init,
  view: TodoApp,
});
