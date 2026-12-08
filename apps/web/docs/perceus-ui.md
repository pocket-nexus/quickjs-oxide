# Perceus-UI framework

Perceus-UI is the Elm-architecture UI framework of PocketJS on `quickjs-oxide`. It targets constrained embedded devices (such as the 240 MHz ESP32-S3 M5Stack StopWatch with 80 MHz octal PSRAM) and lightweight native hosts where virtual DOM diffing and runtime signal dependency graphs break deterministic frame budgets.

## How it works

1. **One linear model root.** All persistent application state lives in a typed `Model` tree held exclusively by the host (`Roots::linear`).
2. **In-place transactions (`tx`).** Developers write natural draft mutations (`d.count += 1`, `d.items.push(...)`), and the front end lowers them into functional-but-in-place (`FBIP`) Perceus shapes verified at compile time.
3. **Compile-time read sets and dirty bits.** After an in-place update the old reference is gone, so reference-equality memoization cannot detect changes. Instead, the compiler computes read sets and write sets per model path, assigns dirty bits to read-equivalence classes, skips unchanged subtrees, and compares scalar values against typed-array slot caches before invoking `ui.*` host operations.
4. **Zero-Node.js toolchain.** `qjsc ui` parses TSX, links modules into one type environment, generates borrowing codecs, compiles the Tailwind utility subset into a `DCST` style table, verifies Perceus ownership declarations, and packs `.pkb` bundles in one Rust binary.

## Example

```tsx
import { defineApp, tx, type Draft, type Focus, View, Text } from "perceus-ui";

interface Model { count: number }

export const init = (): Model => ({ count: 0 });
export const increment = tx((m: Draft<Model>) => { m.count += 1; });

function App(m: Focus<Model>) {
  return (
    <View class="flex flex-col items-center justify-center w-full h-full bg-slate-950 gap-3">
      <Text class="text-4xl font-bold text-emerald-400">{`${m.count}`}</Text>
      <View class="px-4 py-2 rounded-lg bg-emerald-600 active:bg-emerald-500" onPress={() => increment(m)}>
        <Text class="text-white">Increment</Text>
      </View>
    </View>
  );
}

export default defineApp({ init, view: App });
```

## CLI commands

| Command | Purpose |
| --- | --- |
| `qjsc ui check [--json] <entry.tsx>` | Static dialect, style, and Perceus ownership validation |
| `qjsc ui build <entry.tsx> -o <dir>` | Emit `app.oxc`, `styles.bin` (`DCST`), manifest, and build report |
| `qjsc ui test [dir]` | Run pure transaction and headless scene tests |
| `qjsc ui replay <tape>` | Deterministically replay a recorded input tape frame by frame |
| `qjsc ui inspect <dir>` | Report image byte breakdown, dirty-bit classes, and slot budgets |
| `qjsc ui pack <dir> --pak <base.pak>` | Produce an installable `.pkb` device bundle |
| `qjsc ui dev <entry.tsx>` | Watch sources and hot-reload while preserving encoded `Model` state |
| `qjsc ui new <name>` | Scaffold a project (`blank` or `stopwatch`) |
