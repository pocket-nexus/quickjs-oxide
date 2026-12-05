#!/usr/bin/env node
// Zero-dependency TypeScript + JSX -> Perceus-optimal TypeScript compiler & bundler.
//
// Features:
// 1. Resolves relative `.ts` / `.tsx` imports in topological order into a flat script
//    (preserving top-level functions & interfaces for `CallPerceus`, `NewPackedStruct`,
//    `ReusePackedStruct`, `ReuseSpreadLit`, `ReuseArrayWith`, and multi-param `TREE_BORROW`).
// 2. Compile-time `produce(state, draft => { ... })` macro lowering into pure nested
//    object spreads and `.with(idx, ...)` updates with 0 runtime Proxy overhead.
// 3. Full declarative JSX lowering (`<View>`, `<Text>`, `<Image>`, `<Show>`, `<For>`):
//    - Automatic `SlotBank` layout for `(state: S, ctx: number) => void` components
//      (zero manual `allocNodeSlots` or `nb/qb/sb` wiring in user code!), plus backward
//      compatibility with explicit `(state, ctx, nb, qb, sb)` view functions.
//    - Static zero-closure `onPress={...}` extraction (`bindNodeAction` / `bindNodePress`).
//    - Static `class="..."` / `className="..."` Tailwind class string -> style ID table
//      with optional `--emit-styles <manifest.json>`.
// 4. Optional `--strip-types` mode strips TS interfaces & type annotations for plain-JS /
//    QuickJS-NG ablation comparisons from the exact same source code.

import fs from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const COMPILER_DIR = path.dirname(fileURLToPath(import.meta.url));
const RUNTIME_INDEX_FILE = path.resolve(COMPILER_DIR, "../src/index.ts");

const PROP_MAP = {
  x: "PROP_X",
  y: "PROP_Y",
  w: "PROP_W",
  h: "PROP_H",
  opacity: "PROP_OPACITY",
  scaleX: "PROP_SCALE_X",
  scaleY: "PROP_SCALE_Y",
  rotation: "PROP_ROTATION",
  bgColor: "PROP_BG_COLOR",
  fgColor: "PROP_FG_COLOR",
  borderRadius: "PROP_BORDER_RADIUS",
  visible: "PROP_VISIBLE",
  zIndex: "PROP_Z_INDEX",
  value: "PROP_VALUE",
};

const TAG_TO_KIND = {
  View: "NODE_VIEW",
  Text: "NODE_TEXT",
  Image: "NODE_IMAGE",
};

function resolveImportPath(fromDir, spec) {
  if (spec === "perceus-ui" || spec === "@perceus/ui") {
    return RUNTIME_INDEX_FILE;
  }
  const base = path.resolve(fromDir, spec);
  const candidates = [
    base,
    base + ".ts",
    base + ".tsx",
    path.join(base, "index.ts"),
    path.join(base, "index.tsx"),
  ];
  for (const c of candidates) {
    if (fs.existsSync(c) && fs.statSync(c).isFile()) {
      return c;
    }
  }
  throw new Error(`Cannot resolve import "${spec}" from ${fromDir}`);
}

function skipStringOrComment(src, pos) {
  const len = src.length;
  const ch = src[pos];
  if (ch === '"' || ch === "'" || ch === "`") {
    const q = ch;
    pos++;
    while (pos < len && src[pos] !== q) {
      if (src[pos] === "\\") pos++;
      pos++;
    }
    return pos + 1;
  }
  if (ch === "/" && src[pos + 1] === "/") {
    pos += 2;
    while (pos < len && src[pos] !== "\n") pos++;
    return pos;
  }
  if (ch === "/" && src[pos + 1] === "*") {
    pos += 2;
    while (pos < len && !(src[pos] === "*" && src[pos + 1] === "/")) pos++;
    return pos + 2;
  }
  return pos;
}

function findMatchingDelim(src, openPos, openChar, closeChar) {
  let depth = 1;
  let p = openPos + 1;
  while (p < src.length && depth > 0) {
    const next = skipStringOrComment(src, p);
    if (next !== p) {
      p = next;
      continue;
    }
    if (src[p] === openChar) depth++;
    else if (src[p] === closeChar) depth--;
    p++;
  }
  if (depth !== 0) {
    throw new Error(`Unclosed '${openChar}' starting at offset ${openPos}`);
  }
  return p - 1;
}

// ---------------------------------------------------------------------------
// 1. Compile-time `produce(baseExpr, (draft) => { ... })` macro lowering
// ---------------------------------------------------------------------------

function splitTopLevelStatements(body) {
  const stmts = [];
  let start = 0;
  let p = 0;
  let paren = 0;
  let brace = 0;
  let bracket = 0;
  while (p < body.length) {
    const next = skipStringOrComment(body, p);
    if (next !== p) {
      p = next;
      continue;
    }
    const ch = body[p];
    if (ch === "(") paren++;
    else if (ch === ")") paren--;
    else if (ch === "{") brace++;
    else if (ch === "}") brace--;
    else if (ch === "[") bracket++;
    else if (ch === "]") bracket--;
    else if (ch === ";" && paren === 0 && brace === 0 && bracket === 0) {
      const s = body.slice(start, p).trim();
      if (s.length > 0) stmts.push(s);
      start = p + 1;
    }
    p++;
  }
  const tail = body.slice(start).trim();
  if (tail.length > 0) stmts.push(tail);
  return stmts;
}

function parseDraftPath(lhs, draftIdent) {
  let s = lhs.trim();
  if (!s.startsWith(draftIdent)) return null;
  const rest = s.slice(draftIdent.length);
  if (rest.length === 0 || (rest[0] !== "." && rest[0] !== "[")) return null;
  const segs = [];
  let p = 0;
  while (p < rest.length) {
    while (p < rest.length && /\s/.test(rest[p])) p++;
    if (p >= rest.length) break;
    if (rest[p] === ".") {
      p++;
      const m = /^[A-Za-z_$][A-Za-z0-9_$]*/.exec(rest.slice(p));
      if (!m) return null;
      segs.push({ kind: "prop", name: m[0] });
      p += m[0].length;
    } else if (rest[p] === "[") {
      const closeIdx = findMatchingDelim(rest, p, "[", "]");
      segs.push({ kind: "index", expr: rest.slice(p + 1, closeIdx).trim() });
      p = closeIdx + 1;
    } else {
      return null;
    }
  }
  return segs.length > 0 ? segs : null;
}

function replaceDraftReads(expr, draftIdent, baseExpr) {
  const re = new RegExp(`(?<![A-Za-z0-9_$.])${draftIdent}(?=\\.|\\[)`, "g");
  return expr.replace(re, baseExpr);
}

function findTopLevelAssignEq(stmt) {
  let p = 0;
  let paren = 0;
  let brace = 0;
  let bracket = 0;
  while (p < stmt.length) {
    const next = skipStringOrComment(stmt, p);
    if (next !== p) {
      p = next;
      continue;
    }
    const ch = stmt[p];
    if (ch === "(") paren++;
    else if (ch === ")") paren--;
    else if (ch === "{") brace++;
    else if (ch === "}") brace--;
    else if (ch === "[") bracket++;
    else if (ch === "]") bracket--;
    else if (
      ch === "=" &&
      paren === 0 &&
      brace === 0 &&
      bracket === 0 &&
      stmt[p + 1] !== "=" &&
      stmt[p + 1] !== ">" &&
      stmt[p - 1] !== "=" &&
      stmt[p - 1] !== "!" &&
      stmt[p - 1] !== "<" &&
      stmt[p - 1] !== ">"
    ) {
      return p;
    }
    p++;
  }
  return -1;
}

function buildNestedSpreadExpr(baseAccess, mutations) {
  // Each mutation: { segs: [...], rhs: string }
  // Direct value replacement if segs.length === 0
  for (const mut of mutations) {
    if (mut.segs.length === 0) {
      return mut.rhs;
    }
  }
  if (mutations[0].segs[0].kind === "index") {
    // Group by index expression in encounter order and chain `.with(idx, ...)`
    const groups = new Map();
    for (const mut of mutations) {
      if (mut.segs[0].kind !== "index") {
        throw new Error(`Mixed property and index mutations on ${baseAccess}`);
      }
      const idxKey = mut.segs[0].expr;
      if (!groups.has(idxKey)) groups.set(idxKey, []);
      groups.get(idxKey).push({ segs: mut.segs.slice(1), rhs: mut.rhs });
    }
    let curArr = baseAccess;
    for (const [idxExpr, subMuts] of groups.entries()) {
      const elemExpr = buildNestedSpreadExpr(`${baseAccess}[${idxExpr}]`, subMuts);
      curArr = `${curArr}.with(${idxExpr}, ${elemExpr})`;
    }
    return curArr;
  }

  // Object spread: group by top-level property name in encounter order
  const propGroups = new Map();
  for (const mut of mutations) {
    if (mut.segs[0].kind !== "prop") {
      throw new Error(`Expected property segment on ${baseAccess}`);
    }
    const propName = mut.segs[0].name;
    if (!propGroups.has(propName)) propGroups.set(propName, []);
    propGroups.get(propName).push({ segs: mut.segs.slice(1), rhs: mut.rhs });
  }
  const fields = [`...${baseAccess}`];
  for (const [propName, subMuts] of propGroups.entries()) {
    const valExpr = buildNestedSpreadExpr(`${baseAccess}.${propName}`, subMuts);
    fields.push(`${propName}: ${valExpr}`);
  }
  return `{ ${fields.join(", ")} }`;
}

function tryCompileProduceCall(baseExprRaw, draftIdent, recipeBody) {
  const baseExpr = baseExprRaw.trim();
  // Base expression must be a clean identifier (`s`, `state`, `w`) so repeated field reads
  // in `{ ...s, child: { ...s.child, ... } }` do not re-evaluate impure calls!
  if (!/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(baseExpr)) {
    return null;
  }
  const stmts = splitTopLevelStatements(recipeBody);
  if (stmts.length === 0) {
    return { hoisted: [], spreadExpr: baseExpr };
  }
  const hoisted = [];
  const mutations = [];
  for (const st of stmts) {
    if (/^(?:const|let)\s+[A-Za-z_$]/.test(st)) {
      if (mutations.length > 0) {
        // Keep local declarations strictly before mutations for clean hoisting
        return null;
      }
      hoisted.push(replaceDraftReads(st, draftIdent, baseExpr) + ";");
      continue;
    }
    const eqPos = findTopLevelAssignEq(st);
    if (eqPos < 0) return null;
    // Reject compound assignments like `+=` for simplicity unless expanded
    const opChar = st[eqPos - 1];
    let lhsRaw = st.slice(0, eqPos).trim();
    let rhsRaw = st.slice(eqPos + 1).trim();
    if (opChar === "+" || opChar === "-" || opChar === "*" || opChar === "|" || opChar === "&") {
      lhsRaw = st.slice(0, eqPos - 1).trim();
      rhsRaw = `(${replaceDraftReads(lhsRaw, draftIdent, baseExpr)} ${opChar} (${replaceDraftReads(rhsRaw, draftIdent, baseExpr)}))`;
    } else {
      rhsRaw = replaceDraftReads(rhsRaw, draftIdent, baseExpr);
    }
    const segs = parseDraftPath(lhsRaw, draftIdent);
    if (!segs) return null;
    mutations.push({ segs, rhs: rhsRaw });
  }
  if (mutations.length === 0) {
    return { hoisted, spreadExpr: baseExpr };
  }
  return {
    hoisted,
    spreadExpr: buildNestedSpreadExpr(baseExpr, mutations),
  };
}

function transformProduceInModule(source) {
  let out = "";
  let idx = 0;
  const prodRe = /\bproduce\s*\(/g;
  let m;
  while ((m = prodRe.exec(source)) !== null) {
    const callStart = m.index;
    // Skip `function produce(` declaration itself!
    const beforeSlice = source.slice(Math.max(0, callStart - 20), callStart);
    if (/\bfunction\s+$/.test(beforeSlice)) {
      continue;
    }
    const openParen = callStart + m[0].length - 1;
    let closeParen;
    try {
      closeParen = findMatchingDelim(source, openParen, "(", ")");
    } catch {
      continue;
    }
    const inner = source.slice(openParen + 1, closeParen);
    // Split first argument `baseExpr` at top-level comma
    let commaPos = -1;
    let p = 0;
    let par = 0;
    let br = 0;
    let bk = 0;
    while (p < inner.length) {
      const next = skipStringOrComment(inner, p);
      if (next !== p) {
        p = next;
        continue;
      }
      const ch = inner[p];
      if (ch === "(") par++;
      else if (ch === ")") par--;
      else if (ch === "{") br++;
      else if (ch === "}") br--;
      else if (ch === "[") bk++;
      else if (ch === "]") bk--;
      else if (ch === "," && par === 0 && br === 0 && bk === 0) {
        commaPos = p;
        break;
      }
      p++;
    }
    if (commaPos < 0) continue;
    const baseExpr = inner.slice(0, commaPos).trim();
    const recipeSrc = inner.slice(commaPos + 1).trim();
    const arrowMatch =
      /^(?:\(\s*([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^)]*)?\)|([A-Za-z_$][A-Za-z0-9_$]*))\s*(?::\s*void\s*)?=>\s*\{([\s\S]*)\}$/.exec(
        recipeSrc
      );
    if (!arrowMatch) continue;
    const draftIdent = arrowMatch[1] || arrowMatch[2];
    const recipeBody = arrowMatch[3];
    const compiled = tryCompileProduceCall(baseExpr, draftIdent, recipeBody);
    if (!compiled) continue;

    if (compiled.hoisted.length === 0) {
      out += source.slice(idx, callStart) + compiled.spreadExpr;
      idx = closeParen + 1;
      prodRe.lastIndex = idx;
      continue;
    }

    // Check if preceded on the current statement by `return ` or `<ident> = ` so we can hoist cleanly!
    const prefixChunk = source.slice(idx, callStart);
    const stmtMatch = /(?:^|[;{}])\s*(return\s+|[A-Za-z_$][A-Za-z0-9_$]*\s*=\s*)$/.exec(prefixChunk);
    if (stmtMatch) {
      const kwLen = stmtMatch[1].length;
      const beforeStmtKw = prefixChunk.slice(0, prefixChunk.length - kwLen);
      const kwPart = prefixChunk.slice(prefixChunk.length - kwLen);
      out += beforeStmtKw + compiled.hoisted.join(" ") + " " + kwPart + compiled.spreadExpr;
      idx = closeParen + 1;
      prodRe.lastIndex = idx;
    }
  }
  out += source.slice(idx);
  return out;
}

// ---------------------------------------------------------------------------
// 2. Recursive-descent JSX Parser (`<View>`, `<Text>`, `<Image>`, `<Show>`, `<For>`)
// ---------------------------------------------------------------------------

function parseJsxAt(src, startIdx) {
  let pos = startIdx;
  const len = src.length;

  function skipWs() {
    while (pos < len && /\s/.test(src[pos])) pos++;
  }

  function readIdent() {
    const m = /^[A-Za-z_$][A-Za-z0-9_$]*/.exec(src.slice(pos));
    if (!m) {
      throw new Error(`Expected JSX identifier at offset ${pos}: ${src.slice(pos, pos + 40)}`);
    }
    pos += m[0].length;
    return m[0];
  }

  function readBalancedBraces() {
    if (src[pos] !== "{") throw new Error(`Expected '{' at ${pos}`);
    const endBrace = findMatchingDelim(src, pos, "{", "}");
    const content = src.slice(pos + 1, endBrace).trim();
    pos = endBrace + 1;
    return content;
  }

  function readStringLiteral() {
    const quote = src[pos];
    const start = pos;
    pos++;
    while (pos < len && src[pos] !== quote) {
      if (src[pos] === "\\") pos++;
      pos++;
    }
    pos++;
    return src.slice(start, pos);
  }

  function classifyAttrExpr(expr) {
    const isConstNum = /^-?(?:0x[0-9a-fA-F]+|\d+(?:\.\d+)?)$/.test(expr);
    const isConstUpper = /^[A-Z][A-Z0-9_]*$/.test(expr);
    const isConstBool = expr === "true" || expr === "false";
    const isConstStr = /^(['"]).*\1$/.test(expr);
    return {
      kind: isConstNum || isConstUpper || isConstBool || isConstStr ? "static" : "dynamic",
      code: expr,
    };
  }

  function parseElement() {
    skipWs();
    if (src[pos] !== "<") throw new Error(`Expected '<' at ${pos}`);
    pos++;
    const tag = readIdent();
    const attrs = [];
    while (pos < len) {
      skipWs();
      if (src.startsWith("/>", pos)) {
        pos += 2;
        return { tag, attrs, children: [], renderCallback: null };
      }
      if (src[pos] === ">") {
        pos++;
        break;
      }
      const name = readIdent();
      skipWs();
      let value = { kind: "static", code: "true" };
      if (src[pos] === "=") {
        pos++;
        skipWs();
        if (src[pos] === "{") {
          value = classifyAttrExpr(readBalancedBraces());
        } else if (src[pos] === '"' || src[pos] === "'") {
          value = { kind: "static", code: readStringLiteral() };
        } else {
          throw new Error(`Unsupported JSX attribute value for ${name} at ${pos}`);
        }
      }
      attrs.push({ name, value });
    }

    const children = [];
    let renderCallback = null;
    while (pos < len) {
      skipWs();
      if (src.startsWith("</", pos)) {
        pos += 2;
        const closeTag = readIdent();
        if (closeTag !== tag) {
          throw new Error(`Mismatched JSX closing tag </${closeTag}> for <${tag}>`);
        }
        skipWs();
        if (src[pos] !== ">") throw new Error(`Expected '>' after </${closeTag}`);
        pos++;
        return { tag, attrs, children, renderCallback };
      }
      if (src[pos] === "<") {
        children.push(parseElement());
      } else if (src[pos] === "{") {
        const expr = readBalancedBraces();
        if (expr.length === 0 || expr.startsWith("/*")) {
          continue;
        }
        if (tag === "For") {
          renderCallback = expr;
          continue;
        }
        if (tag === "Text") {
          attrs.push({ name: "text", value: classifyAttrExpr(expr) });
          continue;
        }
        throw new Error(
          `Unsupported inline JSX child expression {${expr}} inside <${tag}>; use <Show>, <For>, or <Text>{expr}</Text>`
        );
      } else {
        let textEnd = pos;
        while (textEnd < len && src[textEnd] !== "<" && src[textEnd] !== "{") {
          textEnd++;
        }
        const raw = src.slice(pos, textEnd).trim();
        pos = textEnd;
        if (raw.length > 0) {
          attrs.push({ name: "text", value: { kind: "static", code: JSON.stringify(raw) } });
        }
      }
    }
    throw new Error(`Unclosed JSX element <${tag}>`);
  }

  const root = parseElement();
  return { root, endPos: pos };
}

function getAttr(el, name) {
  for (const a of el.attrs) {
    if (a.name === name) return a.value;
  }
  return null;
}

function splitTopLevelArgs(str) {
  const parts = [];
  let start = 0;
  let p = 0;
  let par = 0;
  let br = 0;
  let bk = 0;
  while (p < str.length) {
    const next = skipStringOrComment(str, p);
    if (next !== p) {
      p = next;
      continue;
    }
    const ch = str[p];
    if (ch === "(") par++;
    else if (ch === ")") par--;
    else if (ch === "{") br++;
    else if (ch === "}") br--;
    else if (ch === "[") bk++;
    else if (ch === "]") bk--;
    else if (ch === "," && par === 0 && br === 0 && bk === 0) {
      parts.push(str.slice(start, p).trim());
      start = p + 1;
    }
    p++;
  }
  const tail = str.slice(start).trim();
  if (tail.length > 0) parts.push(tail);
  return parts;
}

function extractParamNames(paramsStr) {
  const out = [];
  for (const part of splitTopLevelArgs(paramsStr)) {
    const m = /^([A-Za-z_$][A-Za-z0-9_$]*)/.exec(part);
    if (m) {
      const name = m[1];
      if (!/^_?(?:ctx|nb|qb|sb)$/.test(name)) {
        out.push(name);
      }
    }
  }
  return out;
}

function extractLocalNames(bodyPrefix) {
  const out = [];
  const re = /\b(?:const|let)\s+([A-Za-z_$][A-Za-z0-9_$]*)\b/g;
  let m;
  while ((m = re.exec(bodyPrefix)) !== null) {
    out.push(m[1]);
  }
  return out;
}

function exprReferencesAnyIdent(expr, idents) {
  if (!idents || idents.length === 0) return false;
  const set = new Set(idents);
  let p = 0;
  while (p < expr.length) {
    const next = skipStringOrComment(expr, p);
    if (next !== p) {
      p = next;
      continue;
    }
    if (/[A-Za-z_$]/.test(expr[p])) {
      const prev = p > 0 ? expr[p - 1] : "";
      let end = p + 1;
      while (end < expr.length && /[A-Za-z0-9_$]/.test(expr[end])) end++;
      const word = expr.slice(p, end);
      if (prev !== "." && set.has(word)) {
        return true;
      }
      p = end;
      continue;
    }
    p++;
  }
  return false;
}

function emitOnPressOp(nodeVar, exprRaw) {
  const expr = exprRaw.trim();
  // 1. Tuple `[ACT_ID, a, b?, c?, text?, data?]`
  if (expr.startsWith("[") && expr.endsWith("]")) {
    const args = splitTopLevelArgs(expr.slice(1, -1));
    if (args.length >= 1) {
      return `  bindNodePress(ctx, ${nodeVar}, ${args.join(", ")});`;
    }
  }
  // 2. Zero-arg arrow `() => dispatchAction(...)` / `() => dispatchTextAction(...)` /
  //    `() => dispatchPayloadAction(...)` / `() => creator(...)`
  const arrowMatch = /^\(\s*\)\s*=>\s*([\s\S]+)$/.exec(expr);
  if (arrowMatch) {
    let body = arrowMatch[1].trim();
    if (body.startsWith("{") && body.endsWith("}")) {
      body = body.slice(1, -1).trim().replace(/;$/, "").trim();
    }
    const callMatch = /^(dispatchAction|dispatchTextAction|dispatchPayloadAction)\s*\(([\s\S]*)\)$/.exec(
      body
    );
    if (callMatch) {
      const fn = callMatch[1];
      const args = splitTopLevelArgs(callMatch[2]);
      if (fn === "dispatchAction" && args.length >= 1) {
        return `  bindNodePress(ctx, ${nodeVar}, ${args.join(", ")});`;
      }
      if (fn === "dispatchTextAction" && args.length >= 2) {
        const a = args[2] || "0";
        const b = args[3] || "0";
        return `  bindNodePress(ctx, ${nodeVar}, ${args[0]}, ${a}, ${b}, 0, ${args[1]});`;
      }
      if (fn === "dispatchPayloadAction" && args.length >= 2) {
        const a = args[2] || "0";
        const text = args[3] || '""';
        return `  bindNodePress(ctx, ${nodeVar}, ${args[0]}, ${a}, 0, 0, ${text}, ${args[1]});`;
      }
    }
    return `  bindNodeAction(ctx, ${nodeVar}, ${body});`;
  }
  // 3. Direct ActionToken expression: `focusWindow(0)`, `moveWindow(0, 120.5, 64.25)`,
  //    `connectWifi("Lab-5G", 5180)`, `payloadAction(ACT, obj)`, etc.
  return `  bindNodeAction(ctx, ${nodeVar}, ${expr});`;
}

function parseForCallback(cbSrc, fnName) {
  const m = /^\(\s*([^)]*)\)\s*(?::[^=]*)?=>\s*([\s\S]+)$/.exec(cbSrc.trim());
  if (!m) {
    const single = /^([A-Za-z_$][A-Za-z0-9_$]*)\s*=>\s*([\s\S]+)$/.exec(cbSrc.trim());
    if (!single) {
      throw new Error(`Expected arrow function inside <For> in ${fnName}, got: ${cbSrc}`);
    }
    return {
      itemParam: single[1],
      indexParam: "_idx: number",
      body: single[2].trim(),
    };
  }
  const rawParams = m[1]
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  const itemParam = rawParams[0] || "_item: unknown";
  const indexParam = rawParams[1] || "_idx: number";
  return { itemParam, indexParam, body: m[2].trim() };
}

function extractReturnOrRootJsx(bodyOrExpr) {
  const trimmed = bodyOrExpr.trim();
  let searchSrc = trimmed;
  if (searchSrc.startsWith("(") && searchSrc.endsWith(")")) {
    searchSrc = searchSrc.slice(1, -1).trim();
  }
  if (searchSrc.startsWith("<")) {
    const { root } = parseJsxAt(searchSrc, 0);
    return { prefixBody: "", suffixBody: "", root };
  }
  if (searchSrc.startsWith("{") && searchSrc.endsWith("}")) {
    const inner = searchSrc.slice(1, -1);
    const retRe = /\breturn\s*(\(\s*)?(?=<(?:View|Text|Image)\b)/g;
    const rm = retRe.exec(inner);
    if (!rm) {
      throw new Error(`Expected JSX return inside <For> callback block`);
    }
    const hasParen = Boolean(rm[1]);
    const jsxStart = rm.index + rm[0].length;
    const { root, endPos } = parseJsxAt(inner, jsxStart);
    let afterPos = endPos;
    while (afterPos < inner.length && /\s/.test(inner[afterPos])) afterPos++;
    if (hasParen && inner[afterPos] === ")") afterPos++;
    while (afterPos < inner.length && /\s/.test(inner[afterPos])) afterPos++;
    if (inner[afterPos] === ";") afterPos++;
    return {
      prefixBody: inner.slice(0, rm.index),
      suffixBody: inner.slice(afterPos),
      root,
    };
  }
  throw new Error(`Unsupported <For> body: ${bodyOrExpr}`);
}

function compileSubtree(rootEl, ctxConfig) {
  // ctxConfig: { fnName, nbExpr, qbExpr, sbExpr, shBaseExpr, lsBaseExpr, styleTable, extraDecls, counters }
  let nodeCount = 0;
  let numCount = 0;
  let strCount = 0;
  const mountLines = [];
  const patchLines = [];
  const loadedNodes = new Map();

  function ensureNodeVar(slotIdx) {
    if (!loadedNodes.has(slotIdx)) {
      const v = `__n_${ctxConfig.uid}_${slotIdx}`;
      loadedNodes.set(slotIdx, v);
      patchLines.push(`  const ${v} = slotNode(ctx, ${ctxConfig.nbExpr} + ${slotIdx});`);
    }
    return loadedNodes.get(slotIdx);
  }

  function resolveClassStyleId(rawCode) {
    const unquoted = JSON.parse(rawCode);
    const norm = unquoted.trim().replace(/\s+/g, " ");
    if (!ctxConfig.styleTable.map.has(norm)) {
      const id = ctxConfig.styleTable.nextId++;
      ctxConfig.styleTable.map.set(norm, id);
    }
    return String(ctxConfig.styleTable.map.get(norm));
  }

  function visit(el, parentVar, anchorExpr) {
    if (el.tag === "Show") {
      const whenAttr = getAttr(el, "when");
      if (!whenAttr) throw new Error(`<Show> requires when={...} in ${ctxConfig.fnName}`);
      const keepAliveAttr = getAttr(el, "keepAlive");
      const keepAliveCode = keepAliveAttr ? keepAliveAttr.code : "false";
      if (el.children.length !== 1) {
        throw new Error(`<Show> in ${ctxConfig.fnName} must have exactly 1 root child element`);
      }
      const showIdx = ctxConfig.counters.shows++;
      const showHelper = `__mount_show_${ctxConfig.fnName}_${showIdx}`;
      const subUid = `sh${showIdx}`;
      const subShIdExpr = `${ctxConfig.shBaseExpr} + ${showIdx}`;
      const subNbVar = `__snb_${showIdx}`;
      const subQbVar = `__sqb_${showIdx}`;
      const subSbVar = `__ssb_${showIdx}`;

      const subCompiled = compileSubtree(el.children[0], {
        ...ctxConfig,
        uid: subUid,
        nbExpr: subNbVar,
        qbExpr: subQbVar,
        sbExpr: subSbVar,
      });

      // Rewrite mount lines for `__mount_show_*` where parameter names are `(ctx, parentId, anchorId, nb, qb, sb)`
      const mountSubCompiled = compileSubtree(el.children[0], {
        ...ctxConfig,
        uid: `${subUid}m`,
        nbExpr: "nb",
        qbExpr: "qb",
        sbExpr: "sb",
        dryPatch: true,
        counters: { shows: ctxConfig.counters.shows, lists: ctxConfig.counters.lists, imgs: ctxConfig.counters.imgs },
      });

      ctxConfig.extraDecls.push(
        [
          `function ${showHelper}(ctx: number, parentId: number, anchorId: number, nb: number, qb: number, sb: number): number {`,
          ...mountSubCompiled.mountLines,
          `  return ${mountSubCompiled.rootMountVar};`,
          `}`,
        ].join("\n")
      );

      mountLines.push(
        `  createShowRegion(ctx, ${parentVar}, ${anchorExpr}, ${subCompiled.nodeCount}, ${subCompiled.numCount}, ${subCompiled.strCount}, ${keepAliveCode});`
      );

      patchLines.push(`  if (syncShowRegion(ctx, ${subShIdExpr}, ${whenAttr.code}, ${showHelper})) {`);
      if (subCompiled.patchLines.length > 0) {
        patchLines.push(`    const ${subNbVar} = showNodeBase(ctx, ${subShIdExpr});`);
        if (subCompiled.numCount > 0) {
          patchLines.push(`    const ${subQbVar} = showNumBase(ctx, ${subShIdExpr});`);
        }
        if (subCompiled.strCount > 0) {
          patchLines.push(`    const ${subSbVar} = showStrBase(ctx, ${subShIdExpr});`);
        }
        for (const pl of subCompiled.patchLines) {
          patchLines.push("  " + pl);
        }
      }
      patchLines.push(`  }`);
      return null;
    }

    if (el.tag === "For") {
      const eachAttr = getAttr(el, "each");
      const keyAttr = getAttr(el, "key");
      if (!eachAttr || !keyAttr || !el.renderCallback) {
        throw new Error(`<For> in ${ctxConfig.fnName} requires each={...}, key={...}, and {(item, idx) => <.../>}`);
      }
      const verAttr = getAttr(el, "version");
      const maxRowsAttr = getAttr(el, "maxRows");
      const poolAttr = getAttr(el, "poolNodes");
      const verCode = verAttr ? verAttr.code : "-1";
      const maxRowsCode = maxRowsAttr ? maxRowsAttr.code : "16";
      const poolCode = poolAttr ? poolAttr.code : "true";

      const listIdx = ctxConfig.counters.lists++;
      const keyHelper = `__key_for_${ctxConfig.fnName}_${listIdx}`;
      const mountHelper = `__mount_for_${ctxConfig.fnName}_${listIdx}`;
      const patchHelper = `__patch_for_${ctxConfig.fnName}_${listIdx}`;
      const listIdExpr = `${ctxConfig.lsBaseExpr} + ${listIdx}`;

      let keyFnRef = keyAttr.code.trim();
      if (!/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(keyFnRef)) {
        const keyArrow = /^(?:\(\s*([^)]+)\)|([A-Za-z_$][A-Za-z0-9_$]*))\s*(?::[^=]*)?=>\s*([\s\S]+)$/.exec(keyFnRef);
        if (!keyArrow) {
          throw new Error(`Unsupported <For key={${keyFnRef}}> in ${ctxConfig.fnName}`);
        }
        const kParam = (keyArrow[1] || keyArrow[2]).trim();
        let kBody = keyArrow[3].trim();
        if (!kBody.startsWith("{")) {
          kBody = `{ return ${kBody}; }`;
        }
        ctxConfig.extraDecls.push(`function ${keyHelper}(${kParam}): number ${kBody}`);
        keyFnRef = keyHelper;
      }

      const parsedCb = parseForCallback(el.renderCallback, ctxConfig.fnName);
      const parsedRow = extractReturnOrRootJsx(parsedCb.body);

      const rowParams = [
        ...extractParamNames(`${parsedCb.itemParam}, ${parsedCb.indexParam}`),
        ...extractLocalNames(parsedRow.prefixBody),
      ];
      const rowCompiled = compileSubtree(parsedRow.root, {
        ...ctxConfig,
        uid: `for${listIdx}`,
        nbExpr: "nb",
        qbExpr: "qb",
        sbExpr: "sb",
        dynamicParams: [...(ctxConfig.dynamicParams || []), ...rowParams],
      });

      ctxConfig.extraDecls.push(
        [
          `function ${mountHelper}(ctx: number, parentId: number, anchorId: number, nb: number, qb: number, sb: number): number {`,
          ...rowCompiled.mountLines,
          `  return ${rowCompiled.rootMountVar};`,
          `}`,
          `function ${patchHelper}(${parsedCb.itemParam}, ctx: number, nb: number, qb: number, sb: number, ${parsedCb.indexParam}): void {${parsedRow.prefixBody}`,
          ...rowCompiled.patchLines,
          `${parsedRow.suffixBody}}`,
        ].join("\n")
      );

      mountLines.push(
        `  createKeyedListRegion(ctx, ${parentVar}, ${anchorExpr}, ${maxRowsCode}, ${rowCompiled.nodeCount}, ${rowCompiled.numCount}, ${rowCompiled.strCount}, ${poolCode});`
      );
      patchLines.push(
        `  reconcileKeyedList(ctx, ${listIdExpr}, ${verCode}, ${eachAttr.code}, ${keyFnRef}, ${mountHelper}, ${patchHelper});`
      );
      return null;
    }

    const kindConst = TAG_TO_KIND[el.tag];
    if (!kindConst) {
      throw new Error(`Unknown JSX element <${el.tag}> in ${ctxConfig.fnName}`);
    }
    const mySlot = nodeCount++;
    const mountVar = `__m_${ctxConfig.uid}_${mySlot}`;
    let staticStyle = "-1";
    const staticOps = [];

    for (const attr of el.attrs) {
      if (attr.name === "style") {
        if (attr.value.kind === "static") {
          staticStyle = attr.value.code;
        } else {
          const nVar = ensureNodeVar(mySlot);
          const qIdx = numCount++;
          patchLines.push(`  patchStyle(ctx, ${ctxConfig.qbExpr} + ${qIdx}, ${nVar}, ${attr.value.code});`);
        }
      } else if (attr.name === "class" || attr.name === "className") {
        if (attr.value.kind !== "static" || !/^['"]/.test(attr.value.code)) {
          throw new Error(`JSX ${attr.name} must be a static string literal in ${ctxConfig.fnName}`);
        }
        staticStyle = resolveClassStyleId(attr.value.code);
      } else if (attr.name === "text") {
        if (attr.value.kind === "static") {
          staticOps.push(`  setStaticText(ctx, ${mountVar}, ${attr.value.code});`);
        } else {
          const nVar = ensureNodeVar(mySlot);
          const sIdx = strCount++;
          patchLines.push(`  patchText(ctx, ${ctxConfig.sbExpr} + ${sIdx}, ${nVar}, ${attr.value.code});`);
        }
      } else if (attr.name === "src" && el.tag === "Image") {
        if (attr.value.kind === "static") {
          staticOps.push(`  setStaticImage(${mountVar}, ${attr.value.code});`);
        } else {
          const nVar = ensureNodeVar(mySlot);
          const imgSlot = ctxConfig.counters.imgs++;
          patchLines.push(`  patchImage(ctx, ${imgSlot}, ${nVar}, ${attr.value.code});`);
        }
      } else if (attr.name === "onPress") {
        if (exprReferencesAnyIdent(attr.value.code, ctxConfig.dynamicParams)) {
          const nVar = ensureNodeVar(mySlot);
          patchLines.push(emitOnPressOp(nVar, attr.value.code));
        } else {
          staticOps.push(emitOnPressOp(mountVar, attr.value.code));
        }
      } else if (Object.prototype.hasOwnProperty.call(PROP_MAP, attr.name)) {
        const propConst = PROP_MAP[attr.name];
        if (attr.value.kind === "static") {
          staticOps.push(`  setStaticProp(ctx, ${mountVar}, ${propConst}, ${attr.value.code});`);
        } else {
          const nVar = ensureNodeVar(mySlot);
          const qIdx = numCount++;
          patchLines.push(
            `  patchProp(ctx, ${ctxConfig.qbExpr} + ${qIdx}, ${nVar}, ${propConst}, ${attr.value.code});`
          );
        }
      } else {
        throw new Error(`Unsupported JSX prop "${attr.name}" on <${el.tag}> in ${ctxConfig.fnName}`);
      }
    }

    mountLines.push(
      `  const ${mountVar} = mountNode(ctx, ${ctxConfig.nbExpr} + ${mySlot}, ${kindConst}, ${parentVar}, ${anchorExpr}, ${staticStyle});`
    );
    for (const op of staticOps) {
      mountLines.push(op);
    }
    for (const child of el.children) {
      visit(child, mountVar, "0");
    }
    return mountVar;
  }

  const rootMountVar = visit(rootEl, "parentId", "anchorId");
  return {
    nodeCount,
    numCount,
    strCount,
    rootMountVar,
    mountLines,
    patchLines,
  };
}

function lowerJsxViewFunction(fnName, paramsStr, headBeforeBody, bodySrc, styleTable) {
  const retRegex = /\breturn\s*(\(\s*)?(?=<(?:View|Text|Image)\b)/g;
  const m = retRegex.exec(bodySrc);
  if (!m) return null;

  const hasParen = Boolean(m[1]);
  const jsxStart = m.index + m[0].length;
  const { root, endPos } = parseJsxAt(bodySrc, jsxStart);
  let afterPos = endPos;
  while (afterPos < bodySrc.length && /\s/.test(bodySrc[afterPos])) afterPos++;
  if (hasParen) {
    if (bodySrc[afterPos] !== ")") {
      throw new Error(`Expected ')' after JSX return in ${fnName}`);
    }
    afterPos++;
  }
  while (afterPos < bodySrc.length && /\s/.test(bodySrc[afterPos])) afterPos++;
  if (bodySrc[afterPos] === ";") afterPos++;

  const hasExplicitSlots = /\bnb\s*:/.test(paramsStr) || /\bqb\s*:/.test(paramsStr);
  const extraDecls = [];
  const counters = { shows: 0, lists: 0, imgs: 64 };

  const prefixBody = bodySrc.slice(0, m.index);
  const suffixBody = bodySrc.slice(afterPos);

  const compiled = compileSubtree(root, {
    fnName,
    uid: "r",
    nbExpr: "nb",
    qbExpr: "qb",
    sbExpr: "sb",
    shBaseExpr: "__shBase",
    lsBaseExpr: "__lsBase",
    styleTable,
    extraDecls,
    counters,
    dynamicParams: [...extractParamNames(paramsStr), ...extractLocalNames(prefixBody)],
  });

  if (hasExplicitSlots) {
    return [
      ...extraDecls,
      `const NODES_${fnName}: number = ${compiled.nodeCount};`,
      `const NUMS_${fnName}: number = ${compiled.numCount};`,
      `const STRS_${fnName}: number = ${compiled.strCount};`,
      `function mount_${fnName}(ctx: number, parentId: number, anchorId: number, nb: number, qb: number, sb: number): number {`,
      ...compiled.mountLines,
      `  return ${compiled.rootMountVar};`,
      `}`,
      `${headBeforeBody}{${prefixBody}`,
      ...compiled.patchLines,
      `${suffixBody}}`,
    ].join("\n");
  }

  // Ergonomic auto-slotted component (`(state: S, ctx: number) => void`)!
  const compConst = `__COMP_${fnName}`;
  const slotLoads = [`  const nb = compNodeBase(ctx, ${compConst});`];
  if (compiled.numCount > 0) {
    slotLoads.push(`  const qb = compNumBase(ctx, ${compConst});`);
  }
  if (compiled.strCount > 0) {
    slotLoads.push(`  const sb = compStrBase(ctx, ${compConst});`);
  }
  if (counters.shows > 0) {
    slotLoads.push(`  const __shBase = compShowBase(ctx, ${compConst});`);
  }
  if (counters.lists > 0) {
    slotLoads.push(`  const __lsBase = compListBase(ctx, ${compConst});`);
  }

  return [
    ...extraDecls,
    `const ${compConst}: number = registerCompiledComponent();`,
    `const NODES_${fnName}: number = ${compiled.nodeCount};`,
    `const NUMS_${fnName}: number = ${compiled.numCount};`,
    `const STRS_${fnName}: number = ${compiled.strCount};`,
    `function mount_${fnName}(ctx: number, parentId: number = ROOT_NODE_ID, anchorId: number = 0): number {`,
    `  initCompSlots(ctx, ${compConst}, ${compiled.nodeCount}, ${compiled.numCount}, ${compiled.strCount});`,
    `  const nb = compNodeBase(ctx, ${compConst});`,
    `  const qb = compNumBase(ctx, ${compConst});`,
    `  const sb = compStrBase(ctx, ${compConst});`,
    ...compiled.mountLines,
    `  return ${compiled.rootMountVar};`,
    `}`,
    `${headBeforeBody}{`,
    ...slotLoads,
    prefixBody,
    ...compiled.patchLines,
    `${suffixBody}}`,
    `registerViewMounter(${fnName}, mount_${fnName});`,
  ].join("\n");
}

function transformJsxInModule(source, styleTable) {
  let out = "";
  let idx = 0;
  const fnRe =
    /(?:export\s+)?function\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*\(([^)]*)\)\s*(?::\s*[A-Za-z0-9_<>\[\]\s|]+)?\s*\{/g;
  let m;
  while ((m = fnRe.exec(source)) !== null) {
    const fnStart = m.index;
    const bodyOpen = fnStart + m[0].length - 1;
    const bodyClose = findMatchingDelim(source, bodyOpen, "{", "}");
    const bodySrc = source.slice(bodyOpen + 1, bodyClose);
    const head = source.slice(fnStart, bodyOpen).replace(/^export\s+/, "");
    if (/<(?:View|Text|Image)\b/.test(bodySrc)) {
      const lowered = lowerJsxViewFunction(m[1], m[2], head, bodySrc, styleTable);
      if (lowered) {
        out += source.slice(idx, fnStart) + lowered;
        idx = bodyClose + 1;
        fnRe.lastIndex = idx;
        continue;
      }
    }
  }
  out += source.slice(idx);
  return out;
}

function stripExportsAndImports(source) {
  const nsAliases = [];
  const nsRe = /^\s*import\s+\*\s+as\s+([A-Za-z_$][A-Za-z0-9_$]*)\s+from\s+['"][^'"]+['"]\s*;?\s*$/gm;
  let nm;
  while ((nm = nsRe.exec(source)) !== null) {
    nsAliases.push(nm[1]);
  }
  let out = source
    .replace(/^\s*import\s+[\s\S]*?from\s+['"][^'"]+['"]\s*;?\s*$/gm, "")
    .replace(/^\s*export\s+\*\s+from\s+['"][^'"]+['"]\s*;?\s*$/gm, "")
    .replace(/^(\s*)export\s+(interface|type|function|const|let)\b/gm, "$1$2");
  for (const ns of nsAliases) {
    const refRe = new RegExp(`(?<![A-Za-z0-9_$.])${ns}\\.([A-Za-z_$][A-Za-z0-9_$]*)`, "g");
    out = out.replace(refRe, "$1");
  }
  return out;
}

function stripTypeScriptAnnotations(source) {
  return stripTypeScriptTypes(source, { mode: "strip" });
}

export function bundlePerceusTs(
  entryFile,
  { stripTypes = false, styleBase = 1000 } = {}
) {
  const visited = new Set();
  const ordered = [];
  const styleTable = {
    nextId: styleBase,
    map: new Map(),
  };

  function walk(filePath) {
    const abs = path.resolve(filePath);
    if (visited.has(abs)) return;
    visited.add(abs);
    const raw = fs.readFileSync(abs, "utf8");
    const dir = path.dirname(abs);
    const importRe = /^\s*import\s+[\s\S]*?from\s+['"]([^'"]+)['"]\s*;?/gm;
    const reExportRe = /^\s*export\s+\*\s+from\s+['"]([^'"]+)['"]\s*;?/gm;
    const isResolvableSpec = (spec) =>
      spec.startsWith(".") || spec === "perceus-ui" || spec === "@perceus/ui";
    let m;
    while ((m = importRe.exec(raw)) !== null) {
      if (isResolvableSpec(m[1])) walk(resolveImportPath(dir, m[1]));
    }
    while ((m = reExportRe.exec(raw)) !== null) {
      if (isResolvableSpec(m[1])) walk(resolveImportPath(dir, m[1]));
    }
    const baseName = path.basename(abs);
    const produceLowered = baseName === "produce.ts" ? raw : transformProduceInModule(raw);
    const jsxLowered = transformJsxInModule(produceLowered, styleTable);
    if (jsxLowered !== produceLowered && abs !== RUNTIME_INDEX_FILE && !visited.has(RUNTIME_INDEX_FILE)) {
      walk(RUNTIME_INDEX_FILE);
    }
    const cleaned = stripExportsAndImports(jsxLowered).trim();
    if (cleaned.length > 0) {
      ordered.push(`// --- module: ${baseName} ---\n${cleaned}`);
    }
  }

  walk(entryFile);
  let combined = `"use strict";\n\n` + ordered.join("\n\n") + "\n";
  if (stripTypes) {
    combined = stripTypeScriptAnnotations(combined);
  }
  return {
    code: combined,
    styles: Object.fromEntries(styleTable.map.entries()),
  };
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const args = process.argv.slice(2);
  if (args.length === 0 || args.includes("--help")) {
    console.log(
      "Usage: node compile.mjs <entry.ts|tsx> [--out <bundle.ts>] [--strip-types] [--emit-styles <styles.json>] [--style-base <n>]"
    );
    process.exit(0);
  }
  const entry = args[0];
  const outIdx = args.indexOf("--out");
  const emitStylesIdx = args.indexOf("--emit-styles");
  const styleBaseIdx = args.indexOf("--style-base");
  const stripTypes = args.includes("--strip-types");
  const styleBase = styleBaseIdx >= 0 && args[styleBaseIdx + 1] ? Number(args[styleBaseIdx + 1]) : 1000;

  const result = bundlePerceusTs(entry, { stripTypes, styleBase });
  if (emitStylesIdx >= 0 && args[emitStylesIdx + 1]) {
    const sp = path.resolve(args[emitStylesIdx + 1]);
    fs.mkdirSync(path.dirname(sp), { recursive: true });
    fs.writeFileSync(sp, JSON.stringify(result.styles, null, 2) + "\n", "utf8");
  }
  if (outIdx >= 0 && args[outIdx + 1]) {
    const op = path.resolve(args[outIdx + 1]);
    fs.mkdirSync(path.dirname(op), { recursive: true });
    fs.writeFileSync(op, result.code, "utf8");
  } else {
    process.stdout.write(result.code);
  }
}
