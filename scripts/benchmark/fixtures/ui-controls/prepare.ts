/**
 * Reproducible preparation script for the 6 fixed-version UI framework control
 * bundles (`solid`, `vue-vapor`, `octane`, `preact`, `react`, `svelte`) specified
 * in `docs/perceus-ui/quality-and-tooling.md` §7.2.
 *
 * Each control is compiled by its real upstream compiler at its pinned version
 * into a self-contained minified IIFE under `./dist/<control>.min.js`, ready to
 * be compiled into `.oxc` bytecode images and executed on the exact same
 * `quickjs-oxide` binary (`qjs --ui-flat-host`) as Perceus-UI.
 */

import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { BunPlugin } from "bun";

const HERE = resolve(fileURLToPath(new URL(".", import.meta.url)));
const SRC_DIR = join(HERE, "src");
const DIST_DIR = join(HERE, "dist");

const SEARCH_ROOTS = [
  process.env.POCKETJS_NODE_ROOT ?? "/Users/eric/projects/m5stack-firmware/third_party/pocketjs",
  process.env.AX333_NODE_ROOT ?? "/Users/eric/projects/ax333",
  HERE,
].filter((p) => existsSync(join(p, "node_modules")));

const PREACT_CACHE_FALLBACK = join(
  homedir(),
  ".bun/install/cache/preact@11.0.0-f904297ec5ea90bd@@@1",
);

function resolveFromRoots(specifier: string, importer?: string): string {
  for (const root of SEARCH_ROOTS) {
    try {
      const r = Bun.resolveSync(specifier, root);
      if (isAbsolute(r) && !r.endsWith(".d.ts")) return r;
    } catch {}
  }
  if (importer && importer.includes("/node_modules/")) {
    try {
      const r = Bun.resolveSync(specifier, dirname(importer));
      if (isAbsolute(r) && !r.endsWith(".d.ts")) return r;
    } catch {}
  }
  if (specifier === "preact" && existsSync(PREACT_CACHE_FALLBACK)) {
    return join(PREACT_CACHE_FALLBACK, "dist/preact.mjs");
  }
  if (specifier === "preact/jsx-runtime" && existsSync(PREACT_CACHE_FALLBACK)) {
    return join(PREACT_CACHE_FALLBACK, "jsx-runtime/dist/jsxRuntime.mjs");
  }
  if (specifier === "preact/package.json" && existsSync(PREACT_CACHE_FALLBACK)) {
    return join(PREACT_CACHE_FALLBACK, "package.json");
  }
  throw new Error(`Cannot resolve package '${specifier}' across ${SEARCH_ROOTS.join(", ")}`);
}

function readPkgVersion(pkgName: string): string {
  const p = resolveFromRoots(`${pkgName}/package.json`);
  return (JSON.parse(readFileSync(p, "utf8")) as { version: string }).version;
}

const QUICKJS_GLOBAL_BANNER = `(function(g){
if(typeof g.queueMicrotask!=="function"){g.queueMicrotask=function(fn){Promise.resolve().then(fn);};}
if(typeof g.performance!=="object"||!g.performance){var t0=Date.now();g.performance={now:function(){return Date.now()-t0;}};}
if(typeof g.setTimeout!=="function"){var _tid=1,_q=new Set();g.setTimeout=function(fn){var id=_tid++;_q.add(id);Promise.resolve().then(function(){if(_q.delete(id)&&typeof fn==="function")fn();});return id;};g.clearTimeout=function(id){_q.delete(id);};}
if(typeof g.EventTarget!=="function"){g.EventTarget=function EventTarget(){};}
if(typeof g.console!=="object"||!g.console){g.console={log:function(s){if(typeof print==="function")print(s);},warn:function(){},error:function(){}};}
})(globalThis);`;

function makePackageResolverPlugin(
  aliases: Record<string, string> = {},
  extraResolvers?: (spec: string, importer?: string) => string | undefined,
): BunPlugin {
  return {
    name: "control-pkg-resolver",
    setup(build) {
      build.onResolve({ filter: /.*/ }, (args) => {
        if (Object.hasOwn(aliases, args.path)) {
          return { path: aliases[args.path]! };
        }
        if (args.path.startsWith(".") || args.path.startsWith("/")) {
          return undefined;
        }
        if (args.path.startsWith("node:") || args.path.startsWith("bun")) {
          return undefined;
        }
        const custom = extraResolvers?.(args.path, args.importer);
        if (custom) return { path: custom };
        try {
          return { path: resolveFromRoots(args.path, args.importer) };
        } catch {
          return undefined;
        }
      });
    },
  };
}

async function bundleControl(opts: {
  name: string;
  entry: string;
  plugins: BunPlugin[];
  define?: Record<string, string>;
  conditions?: string[];
}): Promise<{ outPath: string; bytes: number; sha256: string }> {
  const result = await Bun.build({
    entrypoints: [opts.entry],
    outdir: DIST_DIR,
    naming: `${opts.name}.min.js`,
    target: "browser",
    format: "iife",
    banner: QUICKJS_GLOBAL_BANNER,
    minify: true,
    conditions: opts.conditions ?? ["browser", "module", "import", "default"],
    define: {
      "process.env.NODE_ENV": '"production"',
      ...(opts.define ?? {}),
    },
    plugins: opts.plugins,
  });
  if (!result.success) {
    const msgs = result.logs.map((l) => l.message || String(l)).join("\n");
    throw new Error(`Failed to build ${opts.name}:\n${msgs}`);
  }
  const outPath = join(DIST_DIR, `${opts.name}.min.js`);
  const buf = readFileSync(outPath);
  const sha256 = createHash("sha256").update(buf).digest("hex");
  return { outPath, bytes: statSync(outPath).size, sha256 };
}

// 1. Solid (`solid-js@1.9.14` + `babel-preset-solid@1.9.12` `{ generate: "universal" }`)
async function buildSolid() {
  const babel = await import(resolveFromRoots("@babel/core"));
  const presetSolid = (await import(resolveFromRoots("babel-preset-solid"))).default;
  const presetTs = (await import(resolveFromRoots("@babel/preset-typescript"))).default;
  const rendererPath = join(SRC_DIR, "solid/renderer.ts");

  const solidBabelPlugin: BunPlugin = {
    name: "solid-universal-jsx",
    setup(build) {
      build.onLoad({ filter: /solid\/entry\.tsx$/ }, (args) => {
        const src = readFileSync(args.path, "utf8");
        const out = babel.transformSync(src, {
          filename: args.path,
          presets: [
            [presetSolid, { generate: "universal", moduleName: rendererPath }],
            [presetTs, { isTSX: true, allExtensions: true }],
          ],
        });
        return { contents: out?.code ?? "", loader: "js" };
      });
    },
  };

  const solidPkgDir = dirname(resolveFromRoots("solid-js/package.json"));
  const solidAliases: Record<string, string> = {
    "solid-js": join(solidPkgDir, "dist/solid.js"),
    "solid-js/universal": join(solidPkgDir, "universal/dist/universal.js"),
  };

  return bundleControl({
    name: "solid",
    entry: join(SRC_DIR, "solid/entry.tsx"),
    plugins: [solidBabelPlugin, makePackageResolverPlugin(solidAliases)],
  });
}

// 2. Vue Vapor (`vue@3.6.0-rc.1` + `vue-jsx-vapor@3.2.19`)
async function buildVueVapor() {
  const ts = (await import(resolveFromRoots("typescript"))).default;
  const { transformVueJsxVapor } = await import(resolveFromRoots("vue-jsx-vapor/api"));
  const rawHelpers = await import(resolveFromRoots("@vue-jsx-vapor/runtime/raw"));
  const vuePkgPath = resolveFromRoots("vue/package.json");
  const vueRuntimeVapor = join(dirname(vuePkgPath), "dist/vue.runtime-with-vapor.esm-browser.prod.js");
  const flushBridgePath = join(SRC_DIR, "vue-vapor/flush.ts");

  function exposeVaporFlush(source: string): string {
    const file = ts.createSourceFile("vue-runtime.js", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);
    let nextTickName: string | undefined;
    for (const st of file.statements) {
      if (ts.isExportDeclaration(st) && st.exportClause && ts.isNamedExports(st.exportClause)) {
        const exp = st.exportClause.elements.find((e: any) => e.name.text === "nextTick");
        if (exp) nextTickName = (exp.propertyName ?? exp.name).text;
      }
    }
    const decl = file.statements.find(
      (st: any) => ts.isFunctionDeclaration(st) && st.name?.text === nextTickName,
    );
    let pending: string | undefined;
    const findPending = (node: any): void => {
      if (
        ts.isBinaryExpression(node) &&
        node.operatorToken.kind === ts.SyntaxKind.BarBarToken &&
        ts.isIdentifier(node.left) &&
        ts.isIdentifier(node.right)
      ) {
        pending ??= node.left.text;
      }
      ts.forEachChild(node, findPending);
    };
    if (decl) findPending(decl);
    let callback: string | undefined;
    const findCb = (node: any): void => {
      if (
        ts.isBinaryExpression(node) &&
        ts.isIdentifier(node.left) &&
        node.left.text === pending &&
        node.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
        ts.isCallExpression(node.right)
      ) {
        const call = node.right;
        if (
          ts.isPropertyAccessExpression(call.expression) &&
          call.expression.name.text === "then" &&
          call.arguments.length === 1 &&
          ts.isIdentifier(call.arguments[0]!)
        ) {
          callback = call.arguments[0]!.text;
        }
      }
      ts.forEachChild(node, findCb);
    };
    if (pending) findCb(file);
    if (!callback) throw new Error("Failed to locate Vue Vapor scheduler flush callback");
    return `${source}\nimport { installVueFrameFlush as __installFlush } from ${JSON.stringify(flushBridgePath)};\n__installFlush(${callback});\n`;
  }

  const helperMap = new Map<string, string>([
    [rawHelpers.propsHelperId, rawHelpers.propsHelperCode],
    [rawHelpers.vdomHelperId, rawHelpers.vdomHelperCode],
    [rawHelpers.vaporHelperId, rawHelpers.vaporHelperCode],
    [rawHelpers.ssrHelperId, rawHelpers.ssrHelperCode],
  ]);

  const vaporPlugin: BunPlugin = {
    name: "vue-vapor-compiler",
    setup(build) {
      build.onResolve({ filter: /^vue$/ }, () => ({ path: vueRuntimeVapor }));
      build.onLoad({ filter: /vue\.runtime-with-vapor\.esm-browser\.prod\.js$/ }, (args) => ({
        contents: exposeVaporFlush(readFileSync(args.path, "utf8")),
        loader: "js",
      }));
      build.onResolve({ filter: /^\/vue-jsx-vapor\/(?:props|vdom|vapor|ssr)$/ }, (args) => ({
        path: args.path,
        namespace: "vapor-helper",
      }));
      build.onLoad({ filter: /.*/, namespace: "vapor-helper" }, (args) => {
        const c = helperMap.get(args.path);
        return c ? { contents: c, loader: "js" } : undefined;
      });
      build.onLoad({ filter: /vue-vapor\/entry\.tsx$/ }, (args) => {
        const src = readFileSync(args.path, "utf8");
        const transformed = transformVueJsxVapor(src, args.path, {}, false, false, false);
        return { contents: transformed.code, loader: "tsx" };
      });
    },
  };

  return bundleControl({
    name: "vue-vapor",
    entry: join(SRC_DIR, "vue-vapor/entry.tsx"),
    plugins: [vaporPlugin, makePackageResolverPlugin()],
    define: { document: "globalThis.__pocketDocument" },
  });
}

// 3. Octane (`octane@0.1.26` universal compiler & renderer)
async function buildOctane() {
  const { compile: octaneCompile } = await import(resolveFromRoots("octane/compiler"));
  const rendererFile = join(SRC_DIR, "octane/renderer.ts");
  const stubFile = join(SRC_DIR, "octane/profiling-stub.ts");
  const rendererAlias = "@oxide-bench/octane-renderer";

  const octanePlugin: BunPlugin = {
    name: "octane-universal-compiler",
    setup(build) {
      build.onResolve({ filter: /^octane\/profiling$/ }, () => ({ path: stubFile }));
      build.onResolve({ filter: /^\.\/profiling\.js$/ }, (args) =>
        args.importer.replace(/\\/g, "/").includes("/octane/dist/") ? { path: stubFile } : undefined,
      );
      build.onLoad({ filter: /octane\/entry\.tsx$/ }, (args) => {
        const src = readFileSync(args.path, "utf8");
        const compiled = octaneCompile(src, args.path, {
          mode: "client",
          renderer: {
            id: "oxide-flat",
            module: rendererAlias,
            target: "universal",
            server: "unsupported",
            text: "host",
            capabilities: [],
          },
        }) as { code: string };
        return { contents: compiled.code, loader: "js" };
      });
    },
  };

  return bundleControl({
    name: "octane",
    entry: join(SRC_DIR, "octane/entry.tsx"),
    plugins: [octanePlugin, makePackageResolverPlugin({ [rendererAlias]: rendererFile })],
  });
}

// 4. Preact (`preact@11.0.0-beta.0` + minimal DOM shim)
async function buildPreact() {
  return bundleControl({
    name: "preact",
    entry: join(SRC_DIR, "preact/entry.tsx"),
    plugins: [makePackageResolverPlugin()],
  });
}

// 5. React (`react@19.3.1` + `react-reconciler@0.34.0` custom host reconciler)
async function buildReact() {
  return bundleControl({
    name: "react",
    entry: join(SRC_DIR, "react/entry.tsx"),
    plugins: [makePackageResolverPlugin()],
  });
}

// 6. Svelte 5 (`svelte@5.59.2` custom renderer + runes)
async function buildSvelte() {
  const sveltePkgDir = dirname(resolveFromRoots("svelte/package.json"));
  const { compile, compileModule } = await import(join(sveltePkgDir, "src/compiler/index.js"));
  const rendererFile = join(SRC_DIR, "svelte/renderer.ts");
  const rendererAlias = "@oxide-bench/svelte-renderer";

  const sveltePlugin: BunPlugin = {
    name: "svelte5-custom-renderer",
    setup(build) {
      build.onLoad({ filter: /\.svelte$/ }, (args) => {
        const src = readFileSync(args.path, "utf8");
        const out = compile(src, {
          filename: args.path,
          generate: "client",
          runes: true,
          dev: false,
          experimental: { customRenderer: rendererAlias },
        } as any);
        return { contents: out.js.code, loader: "js" };
      });
      build.onLoad({ filter: /\.svelte\.ts$/ }, (args) => {
        const transpiled = new Bun.Transpiler({ loader: "ts" }).transformSync(
          readFileSync(args.path, "utf8"),
        );
        const out = compileModule(transpiled, {
          filename: args.path,
          generate: "client",
          dev: false,
        } as any);
        return { contents: out.js.code, loader: "js" };
      });
    },
  };

  const svelteResolver = (spec: string): string | undefined => {
    if (spec === "svelte") return join(sveltePkgDir, "src/index-client.js");
    if (spec === "svelte/renderer") return join(sveltePkgDir, "src/renderer/index.js");
    if (spec === "svelte/reactivity") return join(sveltePkgDir, "src/reactivity/index-client.js");
    if (spec === "svelte/internal/flags/custom-renderer") {
      return join(sveltePkgDir, "src/internal/flags/custom-renderer.js");
    }
    return undefined;
  };

  return bundleControl({
    name: "svelte",
    entry: join(SRC_DIR, "svelte/entry.svelte.ts"),
    conditions: ["svelte-custom-renderer", "browser", "module", "import", "default"],
    plugins: [
      sveltePlugin,
      makePackageResolverPlugin({ [rendererAlias]: rendererFile }, svelteResolver),
    ],
  });
}

async function main() {
  mkdirSync(DIST_DIR, { recursive: true });
  const solid = await buildSolid();
  const vueVapor = await buildVueVapor();
  const octane = await buildOctane();
  const preact = await buildPreact();
  const react = await buildReact();
  const svelte = await buildSvelte();

  const versions = {
    schema: 1,
    controls: {
      solid: {
        package: "solid-js",
        version: readPkgVersion("solid-js"),
        compiler: `babel-preset-solid@${readPkgVersion("babel-preset-solid")}`,
        renderingPath: "idiomatic non-DOM universal renderer (solid-js/universal)",
        bundle: "dist/solid.min.js",
        minifiedBytes: solid.bytes,
        sha256: solid.sha256,
      },
      "vue-vapor": {
        package: "vue",
        version: readPkgVersion("vue"),
        compiler: `vue-jsx-vapor@${readPkgVersion("vue-jsx-vapor")}`,
        renderingPath: "Vue 3.6 Vapor mode (createVaporApp + createFor + minimal template shim)",
        bundle: "dist/vue-vapor.min.js",
        minifiedBytes: vueVapor.bytes,
        sha256: vueVapor.sha256,
      },
      octane: {
        package: "octane",
        version: readPkgVersion("octane"),
        compiler: `octane/compiler@${readPkgVersion("octane")}`,
        renderingPath: "idiomatic non-DOM universal renderer (octane/universal/native)",
        bundle: "dist/octane.min.js",
        minifiedBytes: octane.bytes,
        sha256: octane.sha256,
      },
      preact: {
        package: "preact",
        version: readPkgVersion("preact"),
        compiler: "Bun JSX (preact/jsx-runtime)",
        renderingPath: "minimal DOM shim (no official universal non-DOM renderer)",
        bundle: "dist/preact.min.js",
        minifiedBytes: preact.bytes,
        sha256: preact.sha256,
      },
      react: {
        package: "react",
        version: readPkgVersion("react"),
        compiler: `react-reconciler@${readPkgVersion("react-reconciler")}`,
        renderingPath: "idiomatic non-DOM custom host reconciler (react-reconciler)",
        bundle: "dist/react.min.js",
        minifiedBytes: react.bytes,
        sha256: react.sha256,
      },
      svelte: {
        package: "svelte",
        version: readPkgVersion("svelte"),
        compiler: `svelte/compiler@${readPkgVersion("svelte")}`,
        renderingPath: "Svelte 5 custom renderer (svelte/renderer, runes mode)",
        bundle: "dist/svelte.min.js",
        minifiedBytes: svelte.bytes,
        sha256: svelte.sha256,
      },
    },
  };

  writeFileSync(join(HERE, "VERSIONS.json"), JSON.stringify(versions, null, 2) + "\n");
  for (const [k, v] of Object.entries(versions.controls)) {
    console.log(`Built ${k} (${v.package}@${v.version}): ${v.minifiedBytes} B [sha256=${v.sha256.slice(0, 12)}]`);
  }
}

await main();
