#!/usr/bin/env node
/**
 * Differential TypeScript frontend oracle for QuickJS-Oxide.
 *
 * Compares observable stdout of a TypeScript syntax corpus across:
 *   1. Reference oracle (`tsc` -> `node`, plus `node` native TS execution on erasable cases)
 *   2. QuickJS-Oxide direct single-pass TS execution (`qjs --typescript` / `.mts`)
 *   3. QuickJS-Oxide precompiled `.oxc` execution (`qjsc` -> `qjs` when `--qjsc` is present)
 */

import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..", "..");

function parseArgs(argv) {
  const opts = {
    qjs: path.join(REPO_ROOT, "target", "debug", "qjs"),
    qjsc: path.join(REPO_ROOT, "target", "debug", "qjsc"),
    requireTsc: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === "--qjs") opts.qjs = path.resolve(argv[++i]);
    else if (a === "--qjsc") opts.qjsc = path.resolve(argv[++i]);
    else if (a === "--require-tsc") opts.requireTsc = true;
    else if (a === "--help" || a === "-h") {
      console.log(
        "usage: node scripts/checks/check-ts-frontend-oracle.mjs [--qjs PATH] [--qjsc PATH] [--require-tsc]"
      );
      process.exit(0);
    } else {
      throw new Error(`unknown option: ${a}`);
    }
  }
  return opts;
}

function hasCommand(cmd) {
  const res = spawnSync(cmd, ["--version"], { encoding: "utf8" });
  return res.status === 0;
}

function detectNodeTsArgs(tmpDir) {
  const probeTs = path.join(tmpDir, "__node_ts_probe.ts");
  fs.writeFileSync(probeTs, "const __probe: number = 1;\nvoid __probe;\n", "utf8");
  for (const flags of [[], ["--experimental-strip-types"]]) {
    const res = spawnSync(process.execPath, [...flags, probeTs], {
      encoding: "utf8",
    });
    if (res.status === 0) return flags;
  }
  return null;
}

function runChecked(cmd, args, label) {
  const res = spawnSync(cmd, args, { encoding: "utf8" });
  if (res.status !== 0) {
    throw new Error(
      `${label} failed (exit ${res.status}):\n--- stdout ---\n${res.stdout}\n--- stderr ---\n${res.stderr}`
    );
  }
  return res.stdout;
}

const LOG_SHIM = `const __log = (v: unknown): void => {
  const g = globalThis as Record<string, unknown>;
  if (typeof g.print === "function") (g.print as (s: string) => void)(String(v));
  else console.log(String(v));
};\n`;

const SCRIPT_CASES = [
  {
    name: "generics_comparisons_and_arrows",
    erasableOnly: true,
    expectedOut: "true|true|k|10\n",
    code: `${LOG_SHIM}
function identity<T>(x: T): T {
  return x;
}
function pair<A, B>(a: A, b: B): [A, B] {
  return [a, b];
}
const add = <T extends number>(a: T, b: T): number => a + b;
const cmp1 = 3 < 5 && 10 > 2;
const cmp2 = identity<number>(7) < 10 && identity<string>("ok").length >= 2;
const p = pair<string, number>("k", add<number>(4, 6));
__log([cmp1, cmp2, p[0], p[1]].join("|"));
`,
  },
  {
    name: "as_satisfies_nonnull_and_precedence",
    erasableOnly: true,
    expectedOut: "true|11|hi\n",
    code: `${LOG_SHIM}
interface Rec { n?: number; label: string; }
const raw: unknown = 42;
const ok = (raw as number) !== 0 && raw as number > 10;
const cfg = { n: 9, label: "hi" } satisfies Rec;
const val: number = cfg.n! + (cfg.label as string).length;
__log([ok, val, cfg.label].join("|"));
`,
  },
  {
    name: "interfaces_inheritance_types_and_enums",
    erasableOnly: false,
    expectedOut: "3|alpha|47|5\n",
    code: `${LOG_SHIM}
interface Base { id: number; }
interface Named extends Base { name: string; }
type Pair = { a: number; b: number };
const enum Flags { Read = 1, Write = 2, Both = 3, Neg = -5 }
enum Status { Idle = 10, Busy = 20, Computed = (15 as number) + Flags.Write }
const item: Named = { id: Flags.Both, name: "alpha" };
const pairObj: Pair = { a: Status.Idle, b: Status.Busy + Status.Computed };
__log([item.id, item.name, pairObj.a + pairObj.b, -(Flags.Neg)].join("|"));
`,
  },
  {
    name: "classes_modifiers_implements_param_props_and_overloads",
    erasableOnly: false,
    expectedOut: "box|3|17|35\n",
    code: `${LOG_SHIM}
interface Measurable { score(): number; }
abstract class BaseBox {
  abstract score(): number;
  constructor(public width: number, protected height: number = 4) {}
}
class Box extends BaseBox implements Measurable {
  readonly tag!: string;
  declare ghost: number;
  constructor(w: number);
  constructor(w: number, h: number, bonus?: number);
  constructor(w: number, h: number = 4, private readonly bonus: number = 5) {
    super(w as number, h);
    (this as { tag: string }).tag = "box";
  }
  scale(factor: number): number;
  scale(factor: number, add: number): number;
  scale(this: Box, factor: number, add: number = 0): number {
    return this.score() * factor + add;
  }
  override score(): number {
    return this.width * this.height + this.bonus;
  }
}
const b1 = new Box(3);
const b2 = new Box(3, 5, 2);
__log([b1.tag, b1.width, b1.score(), b2.scale(2, 1)].join("|"));
`,
  },
  {
    name: "destructuring_renames_defaults_and_optional_tuples",
    erasableOnly: true,
    expectedOut: "x:2!|none:7?|23|30\n",
    code: `${LOG_SHIM}
function formatItem(
  { title: name = "none", count: n = 2 }: { title?: string; count?: number },
  suffix?: string
): string {
  return name + ":" + n + (suffix ?? "!");
}
const fn = ([first = 10, second = 20]: [number?, number?]): number => first + second;
__log([
  formatItem({ title: "x" }),
  formatItem({ count: 7 }, "?"),
  fn([3]),
  fn([]),
].join("|"));
`,
  },
  {
    name: "regex_templates_utf8_comments_and_asi",
    erasableOnly: true,
    expectedOut: "true|你好 OXIDE 🚀 yes|30\n",
    code: `\uFEFF${LOG_SHIM}
// Leading comment & UTF-8: 中文 🚀
const re: RegExp = /a\\/b<T>\\d+/g;
const hit = re.test("a/b<T>99");
const greet = (who: string): string => \`你好 \${who.toUpperCase()} 🚀 \${1 < 2 ? "yes" : "no"}\`
/* block comment before ASI */
const msg = greet("oxide")
const a = 10
const b = 20
__log([hit, msg, a + b].join("|"))
`,
  },
  {
    name: "function_overloads_and_object_return_types",
    erasableOnly: true,
    expectedOut: "str|5|num|99\n",
    code: `${LOG_SHIM}
function wrap(x: string): { kind: string; len: number };
function wrap(x: number): { kind: string; len: number };
function wrap(x: string | number): { kind: string; len: number } {
  return typeof x === "string"
    ? { kind: "str", len: x.length }
    : { kind: "num", len: x };
}
const r1 = wrap("hello");
const r2 = wrap(99);
__log([r1.kind, r1.len, r2.kind, r2.len].join("|"));
`,
  },
];

function runEsmCase(opts, tmpDir, tscAvailable) {
  const esmDir = path.join(tmpDir, "esm");
  fs.mkdirSync(esmDir, { recursive: true });

  // Declaration-only `.d.mts` with NO `.mts`/`.mjs` runtime file proves `import type` is erased cleanly.
  const ghostDts = path.join(esmDir, "ghost_only.d.mts");
  fs.writeFileSync(
    ghostDts,
    "export type Ghost = { unused: boolean };\n",
    "utf8"
  );

  const depCode = `
export interface Item {
  id: number;
  label: string;
}
export enum Kind {
  Alpha = 10,
  Beta = 25,
}
export function compute(x: number): number;
export function compute(x: number, mult?: number): number;
export function compute(x: number, mult: number = 3): number {
  return x * mult;
}
export default 7;
`;

  const makeMainCode = (depSpec) => `import type { Ghost } from "./ghost_only.mjs";
import baseVal, { type Item, Kind, compute } from "${depSpec}";
${LOG_SHIM}
export type ReExportedGhost = Ghost;
export interface PublicSummary { total: number; }
export const enum LocalMask { Bit = 4 }
const item: Item = { id: baseVal + LocalMask.Bit, label: "esm" };
const summary: PublicSummary = { total: item.id + Kind.Alpha + Kind.Beta + compute(5) };
export { type Item, summary };
__log([item.label, item.id, summary.total].join("|"));
`;

  const depMts = path.join(esmDir, "dep.mts");
  const mainDirectMts = path.join(esmDir, "main_direct.mts");
  fs.writeFileSync(depMts, depCode, "utf8");
  fs.writeFileSync(mainDirectMts, makeMainCode("./dep.mts"), "utf8");

  const qjsDirectOut = runChecked(
    opts.qjs,
    [mainDirectMts],
    "qjs direct esm (main_direct.mts)"
  );

  if (tscAvailable) {
    const mainTscMts = path.join(esmDir, "main.mts");
    const tscOut = path.join(esmDir, "tsc-out");
    fs.writeFileSync(mainTscMts, makeMainCode("./dep.mjs"), "utf8");
    fs.mkdirSync(tscOut, { recursive: true });
    runChecked(
      "tsc",
      [
        "--target",
        "ES2022",
        "--module",
        "NodeNext",
        "--moduleResolution",
        "NodeNext",
        "--strict",
        "false",
        "--skipLibCheck",
        "--outDir",
        tscOut,
        depMts,
        mainTscMts,
      ],
      "tsc compile esm"
    );
    const refOut = runChecked(
      process.execPath,
      [path.join(tscOut, "main.mjs")],
      "node(tsc esm) main.mjs"
    );
    if (qjsDirectOut !== refOut) {
      throw new Error(
        `[esm_type_imports_exports_and_enums] qjs(direct .mts) mismatch:\n  expected: ${JSON.stringify(refOut)}\n  got:      ${JSON.stringify(qjsDirectOut)}`
      );
    }
  } else if (qjsDirectOut !== "esm|11|61\n") {
    throw new Error(
      `[esm_type_imports_exports_and_enums] unexpected output without tsc: ${JSON.stringify(qjsDirectOut)}`
    );
  }
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (!fs.existsSync(opts.qjs)) {
    throw new Error(`qjs binary not found at ${opts.qjs}`);
  }
  const hasQjsc = fs.existsSync(opts.qjsc);

  const tscAvailable = hasCommand("tsc");
  if (opts.requireTsc && !tscAvailable) {
    throw new Error("--require-tsc set but `tsc` was not found on PATH");
  }
  if (!tscAvailable) {
    console.log(
      "note: `tsc` not on PATH; using Node native TS execution on erasable cases"
    );
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "oxide-ts-oracle-"));
  try {
    const nodeTsArgs = detectNodeTsArgs(tmpDir);
    for (const tc of SCRIPT_CASES) {
      const tsPath = path.join(tmpDir, `${tc.name}.ts`);
      fs.writeFileSync(tsPath, tc.code, "utf8");

      let refOut = null;
      if (tscAvailable) {
        const tscOutDir = path.join(tmpDir, `tsc-${tc.name}`);
        fs.mkdirSync(tscOutDir, { recursive: true });
        runChecked(
          "tsc",
          [
            "--target",
            "ES2022",
            "--module",
            "CommonJS",
            "--strict",
            "false",
            "--skipLibCheck",
            "--outDir",
            tscOutDir,
            tsPath,
          ],
          `tsc compile ${tc.name}`
        );
        refOut = runChecked(
          process.execPath,
          [path.join(tscOutDir, `${tc.name}.js`)],
          `node(tsc) ${tc.name}`
        );
        if (refOut !== tc.expectedOut) {
          throw new Error(
            `[${tc.name}] tsc output drifted from expectedOut:\n  expected: ${JSON.stringify(tc.expectedOut)}\n  tsc:      ${JSON.stringify(refOut)}`
          );
        }
      }

      if (tc.erasableOnly && nodeTsArgs !== null) {
        const nodeNativeOut = runChecked(
          process.execPath,
          [...nodeTsArgs, tsPath],
          `node(native ts) ${tc.name}`
        );
        if (refOut !== null && nodeNativeOut !== refOut) {
          throw new Error(
            `[${tc.name}] node(native ts) vs tsc mismatch:\n  tsc:  ${JSON.stringify(refOut)}\n  node: ${JSON.stringify(nodeNativeOut)}`
          );
        }
        if (refOut === null) refOut = nodeNativeOut;
      }

      if (refOut === null) refOut = tc.expectedOut;

      const qjsDirectOut = runChecked(
        opts.qjs,
        ["--typescript", tsPath],
        `qjs --typescript ${tc.name}`
      );
      if (qjsDirectOut !== refOut) {
        throw new Error(
          `[${tc.name}] qjs --typescript mismatch:\n  expected: ${JSON.stringify(refOut)}\n  got:      ${JSON.stringify(qjsDirectOut)}`
        );
      }

      if (hasQjsc) {
        const oxcPath = path.join(tmpDir, `${tc.name}.oxc`);
        runChecked(opts.qjsc, ["-o", oxcPath, tsPath], `qjsc ${tc.name}`);
        const qjsOxcOut = runChecked(
          opts.qjs,
          [oxcPath],
          `qjs(.oxc) ${tc.name}`
        );
        if (qjsOxcOut !== refOut) {
          throw new Error(
            `[${tc.name}] qjs(.oxc) mismatch:\n  expected: ${JSON.stringify(refOut)}\n  got:      ${JSON.stringify(qjsOxcOut)}`
          );
        }
      }
    }

    runEsmCase(opts, tmpDir, tscAvailable);

    const total = SCRIPT_CASES.length + 1;
    console.log(`TS frontend differential oracle passed: ${total}/${total} cases`);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main();
