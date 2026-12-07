// Headless CLI demo harness for running Perceus-UI tutorials without a physical screen.
// Simulates user taps by visible button text (similar to Testing Library's `getByText`),
// keeping the tutorial components themselves 100% free of test-only attributes.

import { MountedElmApp, ROOT_NODE_ID, TreeMockHost } from "../../src/index";

function collectMatchingNodes(
  host: TreeMockHost,
  nodeId: number,
  matcher: (text: string) => boolean,
  out: number[]
): void {
  const n = host.nodes.get(nodeId);
  if (!n || !n.alive) return;
  if (n.text.length > 0 && matcher(n.text)) {
    out.push(n.id);
  }
  for (let i = 0; i < n.children.length; i = i + 1) {
    collectMatchingNodes(host, n.children[i], matcher, out);
  }
}

function bubblePress<S>(app: MountedElmApp<S>, host: TreeMockHost, startId: number, desc: string): void {
  let cur = startId;
  while (cur > 0) {
    if (app.press(cur)) return;
    const n = host.nodes.get(cur);
    cur = n ? n.parent : 0;
  }
  throw new Error(`No onPress handler found for ${desc}`);
}

export function pressText<S>(
  app: MountedElmApp<S>,
  host: TreeMockHost,
  text: string,
  nth: number = 0
): void {
  const matches: number[] = [];
  collectMatchingNodes(host, ROOT_NODE_ID, (t) => t === text, matches);
  if (nth < 0 || nth >= matches.length) {
    throw new Error(`pressText: could not find #${nth} element with text "${text}" (found ${matches.length})`);
  }
  bubblePress(app, host, matches[nth], `"${text}"`);
}

export function pressTextPrefix<S>(
  app: MountedElmApp<S>,
  host: TreeMockHost,
  prefix: string,
  nth: number = 0
): void {
  const matches: number[] = [];
  collectMatchingNodes(host, ROOT_NODE_ID, (t) => t.indexOf(prefix) === 0, matches);
  if (nth < 0 || nth >= matches.length) {
    throw new Error(
      `pressTextPrefix: could not find #${nth} element starting with "${prefix}" (found ${matches.length})`
    );
  }
  bubblePress(app, host, matches[nth], `prefix "${prefix}"`);
}

export function hasText(host: TreeMockHost, text: string): boolean {
  const matches: number[] = [];
  collectMatchingNodes(host, ROOT_NODE_ID, (t) => t === text, matches);
  return matches.length > 0;
}

export function assertEq(actual: unknown, expected: unknown, label: string): void {
  if (actual !== expected) {
    throw new Error(`ASSERT FAILED [${label}]: expected ${expected}, got ${actual}`);
  }
}
