/** @jsxImportSource perceus-ui */
/**
 * Tutorial 08: Three Outlets to Ordinary JavaScript (`D18`–`D21`)
 *
 * Demonstrates:
 * 1. Ordinary TypeScript helper modules (`./08-shared-helpers.ts`) with no special suffix;
 * 2. `Shared<T>` & `Shared<Json>` islands in `Model` updated with `share(...)` and
 *    imported into the linear tree with `pack<T>(...)`;
 * 3. Derived JS values in views (`const matches = searchDirectory(...)`) rendered via `<For>`,
 *    plus borrow-only linear array combinators (`some`, `every`, `find`, `reduce`).
 */

import {
  For,
  Show,
  Text,
  TextInput,
  View,
  defineApp,
  every,
  find,
  local,
  pack,
  reduce,
  share,
  some,
  tx,
  type Draft,
  type Focus,
  type Json,
  type Shared,
} from "perceus-ui";
import { Badge, Button, Card } from "perceus-ui/kit";
import {
  parseBatchLines,
  searchDirectory,
  type DirectoryEntry,
  type SearchMatch,
} from "./08-shared-helpers";

export interface PinnedNote {
  id: number;
  text: string;
  pinned: boolean;
}

export interface SharedOutletsModel {
  directory: Shared<DirectoryEntry[]>;
  manifestMeta: Shared<Json>;
  nextNoteId: number;
  notes: PinnedNote[];
  selectedEntryId: number | null;
}

const INITIAL_DIRECTORY: readonly DirectoryEntry[] = [
  { id: 1, name: "Ada Lovelace", role: "Compiler", tags: ["ir", "perceus"] },
  { id: 2, name: "Grace Hopper", role: "Firmware", tags: ["esp32", "linker"] },
  { id: 3, name: "Susan Kare", role: "Design", tags: ["icons", "watchface"] },
];

export const init = (): SharedOutletsModel => ({
  directory: share([...INITIAL_DIRECTORY]),
  manifestMeta: share<Json>({ version: 1, source: "local-seed" }),
  nextNoteId: 2,
  notes: [{ id: 1, text: "Check zero-GC loop", pinned: true }],
  selectedEntryId: 1,
});

export const selectDirectoryEntry = tx((m: Draft<SharedOutletsModel>, id: number) => {
  m.selectedEntryId = id;
});

export const appendDirectoryMember = tx(
  (m: Draft<SharedOutletsModel>, name: string, role: string) => {
    const trimmed = name.trim();
    if (trimmed.length === 0) return;
    const nextId = m.directory.length + 1;
    m.directory = share([
      ...m.directory,
      { id: nextId, name: trimmed, role, tags: ["team"] },
    ]);
    m.manifestMeta = share<Json>({ version: nextId, source: "updated" });
  },
);

export const importNotesBatch = tx((m: Draft<SharedOutletsModel>, rawLine: string) => {
  const parsed = pack<PinnedNote[]>(parseBatchLines(rawLine));
  for (const note of parsed) {
    m.notes.push({
      id: m.nextNoteId,
      text: note.text,
      pinned: note.pinned,
    });
    m.nextNoteId += 1;
  }
});

export const toggleNotePin = tx((note: Draft<PinnedNote>) => {
  note.pinned = !note.pinned;
});

function DirectoryMatchRow(props: { hit: SearchMatch; onSelect: () => void }) {
  const { hit } = props;
  return (
    <View
      class="px-3 py-1.5 rounded-lg bg-[#0f172a] flex-row items-center justify-between"
      debugName={`dir-hit-${hit.id}`}
      onPress={props.onSelect}
    >
      <Text class="text-sm text-white">{hit.label}</Text>
      <Badge text={`#${hit.score}`} />
    </View>
  );
}

function NoteRow(props: { note: Focus<PinnedNote> }) {
  const { note } = props;
  return (
    <View
      class="px-2.5 py-1 rounded bg-[#1e293b] flex-row items-center justify-between"
      debugName={`note-row-${note.id}`}
      onPress={() => toggleNotePin(note)}
    >
      <Text class="text-xs text-white">{note.text}</Text>
      <Text class="text-xs text-[#fbbf24]">{note.pinned ? "★" : "☆"}</Text>
    </View>
  );
}

function SharedOutletsView(m: Focus<SharedOutletsModel>) {
  const ui = local({ query: "" });

  // `m.directory` is `Shared<DirectoryEntry[]>`, passed directly to ordinary TS
  // `searchDirectory` without escaping any linear model slice, yielding a derived array.
  const matches = searchDirectory(m.directory, ui.query);
  const selected =
    m.selectedEntryId === null
      ? null
      : (m.directory.find((d) => d.id === m.selectedEntryId) ?? null);

  // `D19` borrow-only array combinators on the linear `m.notes` tree:
  const anyPinned = some(m.notes, (n) => n.pinned);
  const allPinned = every(m.notes, (n) => n.pinned);
  const totalChars = reduce(m.notes, (acc, n) => acc + n.text.length, 0);
  const firstPinned = find(m.notes, (n) => n.pinned);

  return (
    <View class="w-full h-full p-4 bg-[#020617] flex-col gap-3">
      <Card
        title="Directory Island (Shared<T>)"
        headerRight={<Badge text={`${matches.length} matches`} tone="info" />}
      >
        <TextInput
          value={ui.query}
          placeholder="Filter directory..."
          debugName="dir-search-input"
          onInput={(q) => {
            ui.query = q;
          }}
        />

        <View class="flex-col gap-1.5">
          <For each={matches} key={(hit) => hit.id}>
            {(hit) => (
              <DirectoryMatchRow
                hit={hit}
                onSelect={() => selectDirectoryEntry(m, hit.id)}
              />
            )}
          </For>
        </View>

        <Show when={selected}>
          {(entry) => (
            <Text class="text-xs text-[#38bdf8]" debugName="selected-member">
              {`Selected: ${entry.name} [${entry.tags.join(", ")}]`}
            </Text>
          )}
        </Show>

        <View class="flex-row gap-2">
          <Button
            label="Add Alan"
            variant="secondary"
            debugName="btn-add-alan"
            onPress={() => appendDirectoryMember(m, "AlanKay", "Design")}
          />
          <Button
            label="Import Notes"
            variant="primary"
            debugName="btn-import-batch"
            onPress={() => importNotesBatch(m, "Check strict build; Ship firmware")}
          />
        </View>
      </Card>

      <Card
        title="Linear Notes (pack<T> & D19 Combinators)"
        headerRight={
          <Badge
            text={allPinned ? "ALL PINNED" : anyPinned ? "SOME PINNED" : "NONE PINNED"}
            tone={anyPinned ? "success" : "default"}
          />
        }
      >
        <Text class="text-xs text-[#94a3b8]" debugName="notes-summary">
          {`Chars: ${totalChars} · Top: ${firstPinned ? firstPinned.text : "none"}`}
        </Text>
        <For each={m.notes} key={(n) => n.id}>
          {(note) => <NoteRow note={note} />}
        </For>
      </Card>
    </View>
  );
}

export default defineApp({
  init,
  view: SharedOutletsView,
});
