/** @jsxImportSource perceus-ui */
/**
 * Cross-Framework Benchmark Workload: Operations (`js-framework-benchmark` scaled to device)
 *
 * Covers:
 * - Create 100 rows / Create 1,000 rows
 * - Replace all rows
 * - Partial update: update every 10th row
 * - Select a row
 * - Swap two rows (index 1 and index N-2)
 * - Remove a single row
 * - Append 100 rows
 * - Clear all rows
 */

import {
  For,
  Text,
  View,
  cx,
  defineApp,
  nextRandom,
  tx,
  type Draft,
  type Focus,
} from "perceus-ui";
import { Button } from "perceus-ui/kit";

const ADJECTIVES: readonly string[] = [
  "pretty",
  "large",
  "big",
  "small",
  "tall",
  "short",
  "long",
  "handsome",
  "plain",
  "quaint",
  "clean",
  "elegant",
  "easy",
  "angry",
  "crazy",
  "helpful",
];

const COLOURS: readonly string[] = [
  "red",
  "yellow",
  "blue",
  "green",
  "pink",
  "brown",
  "purple",
  "white",
  "black",
  "orange",
];

const NOUNS: readonly string[] = [
  "table",
  "chair",
  "house",
  "bbq",
  "desk",
  "car",
  "pony",
  "cookie",
  "sandwich",
  "burger",
  "pizza",
  "mouse",
];

export interface BenchRow {
  id: number;
  label: string;
}

export interface OperationsModel {
  seed: number;
  nextId: number;
  selectedId: number;
  rows: BenchRow[];
}

export const init = (): OperationsModel => ({
  seed: 0x12345678,
  nextId: 1,
  selectedId: 0,
  rows: [],
});

function buildLabel(r1: number, r2: number, r3: number): string {
  const a = ADJECTIVES[Math.floor(r1 * ADJECTIVES.length)]!;
  const c = COLOURS[Math.floor(r2 * COLOURS.length)]!;
  const n = NOUNS[Math.floor(r3 * NOUNS.length)]!;
  return `${a} ${c} ${n}`;
}

export const create100 = tx((m: Draft<OperationsModel>) => {
  m.rows.clear();
  for (let i = 0; i < 100; i++) {
    const r1 = nextRandom(m);
    const r2 = nextRandom(m);
    const r3 = nextRandom(m);
    m.rows.push({ id: m.nextId, label: buildLabel(r1, r2, r3) });
    m.nextId += 1;
  }
});

export const create1000 = tx((m: Draft<OperationsModel>) => {
  m.rows.clear();
  for (let i = 0; i < 1000; i++) {
    const r1 = nextRandom(m);
    const r2 = nextRandom(m);
    const r3 = nextRandom(m);
    m.rows.push({ id: m.nextId, label: buildLabel(r1, r2, r3) });
    m.nextId += 1;
  }
});

export const replaceAll100 = tx((m: Draft<OperationsModel>) => {
  m.rows.clear();
  for (let i = 0; i < 100; i++) {
    const r1 = nextRandom(m);
    const r2 = nextRandom(m);
    const r3 = nextRandom(m);
    m.rows.push({ id: m.nextId, label: buildLabel(r1, r2, r3) });
    m.nextId += 1;
  }
});

export const append100 = tx((m: Draft<OperationsModel>) => {
  for (let i = 0; i < 100; i++) {
    const r1 = nextRandom(m);
    const r2 = nextRandom(m);
    const r3 = nextRandom(m);
    m.rows.push({ id: m.nextId, label: buildLabel(r1, r2, r3) });
    m.nextId += 1;
  }
});

export const updateEvery10th = tx((m: Draft<OperationsModel>) => {
  const len = m.rows.length;
  for (let i = 0; i < len; i += 10) {
    const row = m.rows[i]!;
    row.label = `${row.label} !!!`;
  }
});

export const selectRow = tx((m: Draft<OperationsModel>, id: number) => {
  m.selectedId = id;
});

export const swapRows = tx((m: Draft<OperationsModel>) => {
  if (m.rows.length >= 4) {
    m.rows.swap(1, m.rows.length - 2);
  } else if (m.rows.length >= 2) {
    m.rows.swap(0, m.rows.length - 1);
  }
});

export const removeRow = tx((m: Draft<OperationsModel>, id: number) => {
  m.rows.removeWhere((r) => r.id === id);
  if (m.selectedId === id) {
    m.selectedId = 0;
  }
});

export const clearRows = tx((m: Draft<OperationsModel>) => {
  m.rows.clear();
  m.selectedId = 0;
});

function BenchRowView(props: {
  row: Focus<BenchRow>;
  selected: boolean;
  onSelect: () => void;
  onRemove: () => void;
}) {
  const { row } = props;
  return (
    <View
      class={cx(
        "px-2 py-1 rounded flex-row items-center justify-between",
        props.selected ? "bg-[#1d4ed8]" : "bg-[#0f172a]",
      )}
      debugName={`bench-row-${row.id}`}
      onPress={props.onSelect}
    >
      <Text class="text-xs text-white">{`${row.id}: ${row.label}`}</Text>
      <View
        class="px-2 py-0.5 rounded bg-[#7f1d1d]"
        debugName={`bench-del-${row.id}`}
        onPress={props.onRemove}
      >
        <Text class="text-xs text-white">x</Text>
      </View>
    </View>
  );
}

function OperationsBenchView(m: Focus<OperationsModel>) {
  return (
    <View class="w-full h-full p-3 bg-[#020617] flex-col gap-2">
      <View class="flex-row items-center justify-between">
        <Text class="text-base font-bold text-white">Operations Benchmark</Text>
        <Text class="text-xs text-[#94a3b8]" debugName="ops-summary">
          {`Rows: ${m.rows.length} · Selected: ${m.selectedId}`}
        </Text>
      </View>

      <View class="flex-row flex-wrap gap-1.5">
        <Button label="Create 100" debugName="op-create-100" onPress={() => create100(m)} />
        <Button label="Create 1000" variant="secondary" debugName="op-create-1000" onPress={() => create1000(m)} />
        <Button label="Replace 100" variant="secondary" debugName="op-replace-100" onPress={() => replaceAll100(m)} />
        <Button label="Update 10th" variant="secondary" debugName="op-update-10th" onPress={() => updateEvery10th(m)} />
        <Button label="Swap" variant="secondary" debugName="op-swap" onPress={() => swapRows(m)} />
        <Button label="Append 100" variant="secondary" debugName="op-append-100" onPress={() => append100(m)} />
        <Button label="Clear" variant="danger" debugName="op-clear" onPress={() => clearRows(m)} />
      </View>

      <View class="flex-col gap-1" debugName="ops-table">
        <For each={m.rows} key={(r) => r.id}>
          {(row) => (
            <BenchRowView
              row={row}
              selected={row.id === m.selectedId}
              onSelect={() => selectRow(m, row.id)}
              onRemove={() => removeRow(m, row.id)}
            />
          )}
        </For>
      </View>
    </View>
  );
}

export default defineApp({
  init,
  view: OperationsBenchView,
});
