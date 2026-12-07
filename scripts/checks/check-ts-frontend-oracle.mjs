#!/usr/bin/env node
/**
 * Differential TypeScript frontend oracle for QuickJS-Oxide.
 *
 * Compares observable stdout of a TypeScript syntax corpus across:
 *   1. Reference oracle (`tsc` -> `node`, or `node` native TS stripping when `tsc` is absent)
 *   2. QuickJS-Oxide direct TS parser (`qjs --typescript`)
 *   3. QuickJS-Oxide formal Parser type erasure (`qjsc --ui --strip-types --bundle-only --emit-ts`)
 *      executed in BOTH plain JS `qjs` (without `--typescript`) and `node`.
 *
 * Also runs `tsc --noEmit -p packages/perceus-ui/tsconfig.json` when `tsc` is installed
 * (or required via `--require-tsc`).
 */

import { execFileSync, spawnSync } from "node:child_process";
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

const CASES = [
  {
    name: "generics_comparisons_and_arrows",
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
    code: `${LOG_SHIM}
interface Base { id: number; }
interface Named extends Base { name: string; }
type Pair = { a: number; b: number };
const enum Flags { Read = 1, Write = 2, Both = 3 }
enum Status { Idle = 10, Busy = 20 }
const item: Named = { id: Flags.Both, name: "alpha" };
const pairObj: Pair = { a: Status.Idle, b: Status.Busy };
__log([item.id, item.name, pairObj.a + pairObj.b].join("|"));
`,
  },
  {
    name: "classes_modifiers_implements_and_definite_assign",
    code: `${LOG_SHIM}
interface Measurable { score(): number; }
abstract class BaseBox {
  abstract score(): number;
}
class Box extends BaseBox implements Measurable {
  readonly tag!: string;
  public width: number;
  protected height: number;
  private bonus: number;
  constructor(width: number, height: number, bonus: number = 5) {
    super();
    this.tag = "box";
    this.width = width;
    this.height = height;
    this.bonus = bonus;
  }
  public score(): number {
    return this.width * this.height + this.bonus;
  }
}
const b = new Box(3, 4);
__log([b.tag, b.width, b.score()].join("|"));
`,
  },
  {
    name: "destructuring_renames_defaults_and_optional_params",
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
];

function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (!fs.existsSync(opts.qjs)) {
    throw new Error(`qjs binary not found at ${opts.qjs}`);
  }
  if (!fs.existsSync(opts.qjsc)) {
    throw new Error(`qjsc binary not found at ${opts.qjsc}`);
  }

  const tscAvailable = hasCommand("tsc");
  if (opts.requireTsc && !tscAvailable) {
    throw new Error("--require-tsc set but `tsc` was not found on PATH");
  }

  // 1. Strict TypeScript check on packages/perceus-ui/tsconfig.json
  if (tscAvailable) {
    const tsconfig = path.join(REPO_ROOT, "packages", "perceus-ui", "tsconfig.json");
    runChecked("tsc", ["--noEmit", "-p", tsconfig], "tsc --noEmit packages/perceus-ui");
    console.log("tsc strict typecheck passed: packages/perceus-ui/tsconfig.json");
  } else {
    console.log("note: `tsc` not on PATH; using Node built-in TS execution as reference oracle");
  }

  // 2. Differential execution of TS corpus
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "oxide-ts-oracle-"));
  const runtimeEntry = path.join(REPO_ROOT, "packages", "perceus-ui", "src", "index.ts");
  try {
    for (const tc of CASES) {
      const tsPath = path.join(tmpDir, `${tc.name}.ts`);
      const strippedPath = path.join(tmpDir, `${tc.name}.stripped.js`);
      fs.writeFileSync(tsPath, tc.code, "utf8");

      // Reference oracle
      let refOut;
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
        const compiledJs = path.join(tscOutDir, `${tc.name}.js`);
        refOut = runChecked(process.execPath, [compiledJs], `node(tsc) ${tc.name}`);
      } else {
        // Fallback when tsc is unavailable: Node >= 22.6 supports TS execution directly
        // (for cases without `enum`, or skip enum case on non-tsc hosts).
        if (tc.code.includes("enum ")) {
          // Verify both qjs modes still agree on enum cases!
          refOut = null;
        } else {
          refOut = runChecked(process.execPath, [tsPath], `node(ts) ${tc.name}`);
        }
      }

      // Direct QuickJS-Oxide TS execution
      const qjsDirectOut = runChecked(
        opts.qjs,
        ["--typescript", tsPath],
        `qjs --typescript ${tc.name}`
      );

      // QuickJS-Oxide formal Parser type erasure (`qjsc --ui --strip-types --bundle-only`)
      runChecked(
        opts.qjsc,
        [
          "--ui",
          "--strip-types",
          "--bundle-only",
          "--ui-runtime",
          runtimeEntry,
          "--emit-ts",
          strippedPath,
          tsPath,
        ],
        `qjsc --strip-types ${tc.name}`
      );

      // Plain JS execution of stripped output in BOTH qjs (no --typescript!) and node
      const qjsStrippedOut = runChecked(
        opts.qjs,
        [strippedPath],
        `qjs(plain JS) ${tc.name}`
      );
      const nodeStrippedOut = runChecked(
        process.execPath,
        [strippedPath],
        `node(stripped JS) ${tc.name}`
      );

      const expected = refOut ?? qjsDirectOut;
      if (qjsDirectOut !== expected) {
        throw new Error(
          `[${tc.name}] qjs --typescript mismatch:\n  expected: ${JSON.stringify(expected)}\n  got:      ${JSON.stringify(qjsDirectOut)}`
        );
      }
      if (qjsStrippedOut !== expected) {
        throw new Error(
          `[${tc.name}] qjs(stripped JS) mismatch:\n  expected: ${JSON.stringify(expected)}\n  got:      ${JSON.stringify(qjsStrippedOut)}`
        );
      }
      if (nodeStrippedOut !== expected) {
        throw new Error(
          `[${tc.name}] node(stripped JS) mismatch:\n  expected: ${JSON.stringify(expected)}\n  got:      ${JSON.stringify(nodeStrippedOut)}`
        );
      }
    }
    console.log(`TS frontend differential oracle passed: ${CASES.length}/${CASES.length} cases`);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main();
