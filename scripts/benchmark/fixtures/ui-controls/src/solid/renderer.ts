import { createRenderer } from "solid-js/universal";
import {
  createMirrorElement,
  createMirrorText,
  insertMirrorNode,
  removeMirrorNode,
  replaceMirrorText,
  setMirrorClass,
  type MirrorNode,
} from "../shared";

export function createTextNode(value: string): MirrorNode {
  return createMirrorText(value);
}
export function replaceText(textNode: MirrorNode, value: string): void {
  replaceMirrorText(textNode, value);
}
export function isTextNode(node: MirrorNode): boolean {
  return node.kind === "#text";
}
export function setProp(node: MirrorNode, name: string, value: unknown): void {
  if (name === "class" || name === "className") {
    setMirrorClass(node, value == null ? "" : String(value));
  }
}
export function insertNode(parent: MirrorNode, node: MirrorNode, anchor?: MirrorNode): void {
  insertMirrorNode(parent, node, anchor ?? null);
}
export function removeNode(parent: MirrorNode, node: MirrorNode): void {
  removeMirrorNode(parent, node);
}
export function getParentNode(node: MirrorNode): MirrorNode | undefined {
  return node.parent ?? undefined;
}
export function getFirstChild(node: MirrorNode): MirrorNode | undefined {
  return node.firstChild ?? undefined;
}
export function getNextSibling(node: MirrorNode): MirrorNode | undefined {
  return node.nextSibling ?? undefined;
}

const solidRenderer = createRenderer<MirrorNode>({
  createElement(tag: string) {
    return createMirrorElement(tag);
  },
  createTextNode,
  replaceText,
  isTextNode,
  setProperty: setProp,
  insertNode,
  removeNode,
  getParentNode,
  getFirstChild,
  getNextSibling,
});

export const {
  render,
  effect,
  memo,
  createComponent,
  createElement,
  insert,
  spread,
  mergeProps,
  use,
} = solidRenderer;
