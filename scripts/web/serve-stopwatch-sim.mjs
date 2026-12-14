#!/usr/bin/env node
/**
 * Build & Local Dev Server for the Dual-Mode M5Stack StopWatch Factory Simulator.
 *
 * Outputs all build artifacts into `target/stopwatch-sim/` so the git working
 * tree stays completely clean.
 *
 * Usage:
 *   node scripts/web/serve-stopwatch-sim.mjs [options]
 *
 * Options:
 *   --port <N>      HTTP server port (default: 4660)
 *   --host <addr>   HTTP bind host (default: 127.0.0.1)
 *   --build-only    Build artifacts and exit without starting the HTTP server
 *   --skip-wasm     Skip building `quickjs-oxide-web` WASM + wasm-bindgen
 *   --fast          Build debug WASM instead of `--profile web` for faster iteration
 *   --help, -h      Show this help message
 */

import { execFileSync, spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, "../..");
const APP_DIR = path.join(REPO_ROOT, "apps/web/stopwatch-sim");
const EXAMPLE_ENTRY = path.join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/app.tsx");
const EXAMPLE_IMAGES_DIR = path.join(REPO_ROOT, "examples/perceus-ui/stopwatch-factory/images");
const CARGO_TARGET_DIR = process.env.CARGO_TARGET_DIR
  ? path.resolve(REPO_ROOT, process.env.CARGO_TARGET_DIR)
  : path.join(REPO_ROOT, "target");

const OUT_DIR = path.join(CARGO_TARGET_DIR, "stopwatch-sim");
const ARTIFACTS_DIR = path.join(OUT_DIR, "artifacts");
const PKG_DIR = path.join(OUT_DIR, "pkg");
const DIST_DIR = path.join(OUT_DIR, "dist");

const WASM_TARGET = "wasm32-unknown-unknown";
const WASM_PACKAGE = "quickjs-oxide-web";
const WASM_STEM = "quickjs_oxide_web";

const MIME_TYPES = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".wasm": "application/wasm",
  ".json": "application/json; charset=utf-8",
  ".oxc": "application/octet-stream",
  ".map": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
};

function parseArgs(argv) {
  const opts = {
    port: 4660,
    host: "127.0.0.1",
    buildOnly: false,
    skipWasm: false,
    fast: false,
    help: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") {
      opts.help = true;
    } else if (arg === "--build-only") {
      opts.buildOnly = true;
    } else if (arg === "--skip-wasm") {
      opts.skipWasm = true;
    } else if (arg === "--fast") {
      opts.fast = true;
    } else if (arg === "--port") {
      const next = argv[++i];
      if (!next || !/^\d+$/.test(next)) {
        throw new Error(`Invalid --port value: ${next ?? "(missing)"}`);
      }
      opts.port = Number(next);
    } else if (arg.startsWith("--port=")) {
      const val = arg.slice("--port=".length);
      if (!/^\d+$/.test(val)) throw new Error(`Invalid --port value: ${val}`);
      opts.port = Number(val);
    } else if (arg === "--host") {
      const next = argv[++i];
      if (!next) throw new Error("Missing value for --host");
      opts.host = next;
    } else if (arg.startsWith("--host=")) {
      opts.host = arg.slice("--host=".length);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }
  return opts;
}

function printHelp() {
  console.log(`Usage: node scripts/web/serve-stopwatch-sim.mjs [options]

Options:
  --port <N>      HTTP server port (default: 4660)
  --host <addr>   HTTP bind host (default: 127.0.0.1)
  --build-only    Build artifacts into target/stopwatch-sim/ and exit
  --skip-wasm     Skip building quickjs-oxide-web WASM + wasm-bindgen
  --fast          Use debug WASM profile instead of --profile web
  --help, -h      Show this help message`);
}

function runStep(label, command, args, options = {}) {
  console.log(`\n==> ${label}`);
  console.log(`    $ ${command} ${args.join(" ")}`);
  execFileSync(command, args, {
    cwd: options.cwd ?? REPO_ROOT,
    stdio: "inherit",
    env: options.env ?? process.env,
  });
}

function findQjscBinary() {
  const releaseBin = path.join(CARGO_TARGET_DIR, "release", "qjsc");
  if (existsSync(releaseBin)) return releaseBin;
  const debugBin = path.join(CARGO_TARGET_DIR, "debug", "qjsc");
  if (existsSync(debugBin)) return debugBin;
  return null;
}

function detectWasmToolchain() {
  const candidates = [];
  if (process.env.RUST_WASM_TOOLCHAIN) {
    candidates.push(process.env.RUST_WASM_TOOLCHAIN);
  }
  candidates.push("1.100.0");

  const toolchainToml = path.join(REPO_ROOT, "rust-toolchain.toml");
  if (existsSync(toolchainToml)) {
    const content = readFileSync(toolchainToml, "utf8");
    const match = content.match(/^channel\s*=\s*"([^"]+)"/m);
    if (match?.[1] && !candidates.includes(match[1])) {
      candidates.push(match[1]);
    }
  }
  if (!candidates.includes("stable")) {
    candidates.push("stable");
  }

  for (const tc of candidates) {
    const res = spawnSync("rustup", ["target", "list", "--installed", "--toolchain", tc], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
    });
    if (res.status === 0 && res.stdout.split(/\r?\n/).includes(WASM_TARGET)) {
      return tc;
    }
  }

  throw new Error(
    `No installed rustup toolchain has target '${WASM_TARGET}' (checked: ${candidates.join(", ")}).\n` +
      `Install with: rustup target add --toolchain 1.100.0 ${WASM_TARGET}`,
  );
}

function buildArtifacts(opts) {
  mkdirSync(ARTIFACTS_DIR, { recursive: true });
  mkdirSync(PKG_DIR, { recursive: true });
  mkdirSync(DIST_DIR, { recursive: true });

  // 1. Compile StopWatch Factory `.oxc` + `styles.json` + `manifest.json`
  let qjscBin = findQjscBinary();
  if (!qjscBin) {
    runStep("Building qjsc CLI (release binary not found)", "cargo", [
      "build",
      "-p",
      "quickjs-oxide-cli",
      "--bin",
      "qjsc",
    ]);
    qjscBin = findQjscBinary();
    if (!qjscBin) {
      throw new Error("Failed to locate qjsc binary after cargo build.");
    }
  }

  runStep("Compiling StopWatch Factory AOT artifacts (.oxc + styles.json)", qjscBin, [
    "ui",
    "build",
    EXAMPLE_ENTRY,
    "-o",
    ARTIFACTS_DIR,
  ]);

  // Augment styles.json with all PNG textures in examples/perceus-ui/stopwatch-factory/images/
  const stylesJsonPath = path.join(ARTIFACTS_DIR, "styles.json");
  if (existsSync(stylesJsonPath) && existsSync(EXAMPLE_IMAGES_DIR)) {
    const doc = JSON.parse(readFileSync(stylesJsonPath, "utf8"));
    const images = Array.isArray(doc.images) ? [...doc.images] : [];
    const seen = new Set(images.map((e) => e.path));
    let nextId = images.reduce((m, e) => Math.max(m, e.id + 1), 0);
    for (const file of readdirSync(EXAMPLE_IMAGES_DIR).sort()) {
      if (!file.endsWith(".png")) continue;
      const rel = `images/${file}`;
      if (!seen.has(rel)) {
        images.push({ id: nextId++, path: rel });
        seen.add(rel);
      }
    }
    doc.images = images;
    writeFileSync(stylesJsonPath, JSON.stringify(doc, null, 2));
  }

  // 2. Build quickjs-oxide-web WASM + wasm-bindgen
  if (opts.skipWasm) {
    console.log("\n==> Skipping WASM build (--skip-wasm)");
  } else {
    const toolchain = detectWasmToolchain();
    const cargoArgs = [
      "run",
      toolchain,
      "cargo",
      "build",
      "--target",
      WASM_TARGET,
      "--package",
      WASM_PACKAGE,
    ];
    if (!opts.fast) {
      cargoArgs.push("--profile", "web");
    }

    runStep(
      `Building ${WASM_PACKAGE} WASM (toolchain ${toolchain}, profile ${opts.fast ? "dev" : "web"})`,
      "rustup",
      cargoArgs,
    );

    const wasmProfileDir = opts.fast ? "debug" : "web";
    const wasmFile = path.join(CARGO_TARGET_DIR, WASM_TARGET, wasmProfileDir, `${WASM_STEM}.wasm`);
    if (!existsSync(wasmFile)) {
      throw new Error(`Expected WASM output missing at ${wasmFile}`);
    }

    runStep("Generating wasm-bindgen ESM bindings (--target web)", "wasm-bindgen", [
      wasmFile,
      "--out-dir",
      PKG_DIR,
      "--out-name",
      WASM_STEM,
      "--target",
      "web",
      "--no-typescript",
    ]);
  }

  // 3. Bundle apps/web/stopwatch-sim/main.ts with Bun
  runStep(
    "Bundling StopWatch Simulator frontend (bun build)",
    "bun",
    [
      `--tsconfig-override=${path.join(APP_DIR, "tsconfig.json")}`,
      "build",
      path.join(APP_DIR, "main.ts"),
      "--outdir",
      DIST_DIR,
      "--target",
      "browser",
      "--sourcemap=inline",
    ],
    { cwd: APP_DIR },
  );

  // 4. Copy static HTML + CSS
  console.log("\n==> Copying index.html and styles.css");
  copyFileSync(path.join(APP_DIR, "index.html"), path.join(OUT_DIR, "index.html"));
  copyFileSync(path.join(APP_DIR, "styles.css"), path.join(OUT_DIR, "styles.css"));

  console.log(`\nBuild complete: ${OUT_DIR}`);
}

function startStaticServer(opts) {
  const rootResolved = path.resolve(OUT_DIR);
  const imagesResolved = path.resolve(EXAMPLE_IMAGES_DIR);

  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url ?? "/", `http://${opts.host}:${opts.port}`);
    let pathname = decodeURIComponent(reqUrl.pathname);
    if (pathname === "/") {
      pathname = "/index.html";
    }

    let filePath;
    if (pathname.startsWith("/images/")) {
      const rel = pathname.slice("/images/".length);
      filePath = path.resolve(imagesResolved, rel);
      if (!filePath.startsWith(imagesResolved + path.sep)) {
        res.writeHead(403, { "Content-Type": "text/plain; charset=utf-8" });
        res.end("Forbidden");
        return;
      }
    } else {
      filePath = path.resolve(rootResolved, `.${pathname}`);
      if (!filePath.startsWith(rootResolved + path.sep) && filePath !== rootResolved) {
        res.writeHead(403, { "Content-Type": "text/plain; charset=utf-8" });
        res.end("Forbidden");
        return;
      }
    }

    if (!existsSync(filePath)) {
      res.writeHead(404, { "Content-Type": "text/plain; charset=utf-8" });
      res.end(`Not found: ${pathname}`);
      return;
    }

    const stat = statSync(filePath);
    if (stat.isDirectory()) {
      res.writeHead(403, { "Content-Type": "text/plain; charset=utf-8" });
      res.end("Directory listing disabled");
      return;
    }

    const ext = path.extname(filePath).toLowerCase();
    const contentType = MIME_TYPES[ext] ?? "application/octet-stream";
    const headers = {
      "Content-Type": contentType,
      "Content-Length": String(stat.size),
      "Cache-Control": "no-store",
    };

    if (req.method === "HEAD") {
      res.writeHead(200, headers);
      res.end();
      return;
    }

    try {
      const body = readFileSync(filePath);
      res.writeHead(200, headers);
      res.end(body);
    } catch (err) {
      res.writeHead(500, { "Content-Type": "text/plain; charset=utf-8" });
      res.end(`Failed to read file: ${err instanceof Error ? err.message : String(err)}`);
    }
  });

  server.listen(opts.port, opts.host, () => {
    const url = `http://${opts.host}:${opts.port}/`;
    console.log(`\nStopWatch Factory Dual-Mode Simulator ready!`);
    console.log(`  URL:       ${url}`);
    console.log(`  Serving:   ${rootResolved}`);
    console.log(`  Press Ctrl+C to stop.\n`);
  });

  const shutdown = () => {
    server.close(() => process.exit(0));
  };
  process.on("SIGINT", shutdown);
  process.on("SIGTERM", shutdown);
}

try {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    printHelp();
    process.exit(0);
  }
  buildArtifacts(opts);
  if (!opts.buildOnly) {
    startStaticServer(opts);
  }
} catch (err) {
  console.error(`\nError: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
}
