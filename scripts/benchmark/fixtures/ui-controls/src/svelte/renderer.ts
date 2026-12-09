import { createRenderer } from "svelte/renderer";
import {
  createMirrorComment,
  createMirrorElement,
  createMirrorText,
  insertMirrorNode,
  removeMirrorNode,
  replaceMirrorText,
  setMirrorClass,
  type MirrorNode,
} from "../shared";

export interface SvelteFragment {
  readonly __svelteFrag: true;
  children: Array<MirrorNode | SvelteFragment>;
}

type SNode = MirrorNode | SvelteFragment;
const fragParent = new WeakMap<SNode, SvelteFragment>();

function isFrag(n: SNode | null | undefined): n is SvelteFragment {
  return n != null && (n as SvelteFragment).__svelteFrag === true;
}

function detachFrag(n: SNode): void {
  const fp = fragParent.get(n);
  if (!fp) return;
  const idx = fp.children.indexOf(n);
  if (idx >= 0) fp.children.splice(idx, 1);
  fragParent.delete(n);
}

function flattenNodes(n: SNode): MirrorNode[] {
  if (!isFrag(n)) return [n];
  const items = n.children.splice(0);
  const out: MirrorNode[] = [];
  for (const child of items) {
    fragParent.delete(child);
    out.push(...flattenNodes(child));
  }
  return out;
}

function firstMirrorAnchor(n: SNode | null | undefined): MirrorNode | null {
  if (!n) return null;
  if (!isFrag(n)) return n;
  for (const c of n.children) {
    const f = firstMirrorAnchor(c);
    if (f) return f;
  }
  return null;
}

const svelteRenderer = createRenderer<{
  fragment: SvelteFragment;
  element: MirrorNode;
  text: MirrorNode;
  comment: MirrorNode;
}>({
  createFragment() {
    return { __svelteFrag: true, children: [] };
  },
  createElement(name) {
    return createMirrorElement(name);
  },
  createText(data) {
    return createMirrorText(data);
  },
  createComment(data) {
    return createMirrorComment(data);
  },
  getNodeType(node) {
    if (isFrag(node)) return "fragment";
    if (node.kind === "#comment") return "comment";
    if (node.kind === "#text") return "text";
    return "element";
  },
  getText(node) {
    if (!node || isFrag(node)) return "";
    return node.data;
  },
  getAttribute(el, name) {
    if (name === "class" || name === "className") return el.className || null;
    return null;
  },
  setAttribute(el, key, value) {
    if (key === "class" || key === "className") {
      setMirrorClass(el, value == null ? "" : String(value));
    }
  },
  removeAttribute(el, name) {
    if (name === "class" || name === "className") {
      setMirrorClass(el, "");
    }
  },
  hasAttribute(el, name) {
    return (name === "class" || name === "className") && el.className.length > 0;
  },
  setText(node, text) {
    replaceMirrorText(node, text);
  },
  getFirstChild(parent) {
    if (!parent) return null;
    if (isFrag(parent)) return (parent.children[0] as any) ?? null;
    return parent.firstChild;
  },
  getLastChild(parent) {
    if (!parent) return null;
    if (isFrag(parent)) return (parent.children[parent.children.length - 1] as any) ?? null;
    return parent.lastChild;
  },
  getNextSibling(node) {
    if (!node) return null;
    const fp = fragParent.get(node);
    if (fp) {
      const i = fp.children.indexOf(node);
      return i >= 0 ? ((fp.children[i + 1] as any) ?? null) : null;
    }
    if (isFrag(node)) return null;
    return node.nextSibling;
  },
  getPreviousSibling(node) {
    if (!node) return null;
    const fp = fragParent.get(node);
    if (fp) {
      const i = fp.children.indexOf(node);
      return i > 0 ? ((fp.children[i - 1] as any) ?? null) : null;
    }
    if (isFrag(node)) return null;
    return node.prevSibling;
  },
  getParent(node) {
    if (!node) return null;
    const fp = fragParent.get(node);
    if (fp) return fp as any;
    if (isFrag(node)) return null;
    return node.parent;
  },
  insert(parent, node, anchor) {
    if (!parent || !node) return;
    if (isFrag(parent)) {
      const list = isFrag(node) ? node.children.splice(0) : [node];
      for (const c of list) {
        detachFrag(c);
        if (!isFrag(c) && c.parent) removeMirrorNode(c.parent, c);
        fragParent.set(c, parent);
      }
      if (anchor) {
        const idx = parent.children.indexOf(anchor);
        if (idx >= 0) parent.children.splice(idx, 0, ...list);
        else parent.children.push(...list);
      } else {
        parent.children.push(...list);
      }
      return;
    }
    const anchorMirror = firstMirrorAnchor(anchor);
    const items = flattenNodes(node);
    for (const item of items) {
      detachFrag(item);
      insertMirrorNode(parent, item, anchorMirror);
    }
  },
  remove(node) {
    if (!node) return;
    detachFrag(node);
    if (isFrag(node)) {
      for (const c of node.children.splice(0)) {
        fragParent.delete(c);
        if (!isFrag(c) && c.parent) removeMirrorNode(c.parent, c);
      }
      return;
    }
    if (node.parent) removeMirrorNode(node.parent, node);
  },
  cloneNode(node, deep) {
    if (isFrag(node)) {
      const copy: SvelteFragment = { __svelteFrag: true, children: [] };
      if (deep) {
        for (const c of node.children) {
          const cc = isFrag(c) ? c : c.cloneNode(true);
          fragParent.set(cc, copy);
          copy.children.push(cc);
        }
      }
      return copy as any;
    }
    return node.cloneNode(deep);
  },
} as any);

export default svelteRenderer;
