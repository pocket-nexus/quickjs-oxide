export * from "octane/universal/native";

import {
  createUniversalRoot,
  type UniversalComponent,
  type UniversalHostDriver,
  type UniversalHostParent,
  type UniversalRoot,
} from "octane/universal/native";
import {
  createMirrorElement,
  createMirrorText,
  insertMirrorNode,
  removeMirrorNode,
  replaceMirrorText,
  setMirrorClass,
  type MirrorNode,
} from "../shared";

export const OCTANE_RENDERER_ID = "oxide-flat";

interface FlatContainer {
  root: MirrorNode;
  mirrors: Map<number, MirrorNode>;
}

function textValue(props: Readonly<Record<string, unknown>>): string {
  const v = props.value;
  return v == null ? "" : String(v);
}

function applyProps(node: MirrorNode, props: Record<string, unknown>): void {
  const cls = (props.class ?? props.className) as string | undefined;
  if (cls !== undefined) {
    setMirrorClass(node, cls);
  }
}

function createFlatDriver(): UniversalHostDriver<FlatContainer, MirrorNode> {
  return {
    id: OCTANE_RENDERER_ID,
    capabilities: { text: "host" },
    prepareBatch(container, batch) {
      const { mirrors } = container;
      const resolveParent = (parent: UniversalHostParent): MirrorNode => {
        if (parent === null) return container.root;
        if (typeof parent === "number") {
          const m = mirrors.get(parent);
          if (!m) throw new Error(`Octane unknown parent ${parent}`);
          return m;
        }
        return container.root;
      };
      const resolve = (id: number): MirrorNode => {
        const m = mirrors.get(id);
        if (!m) throw new Error(`Octane unknown node ${id}`);
        return m;
      };
      let applied = false;
      return {
        apply() {
          if (applied) return;
          applied = true;
          for (const cmd of batch.commands) {
            switch (cmd.op) {
              case "create": {
                let m: MirrorNode;
                if (cmd.type === "#text") {
                  m = createMirrorText(textValue(cmd.props));
                } else {
                  m = createMirrorElement(cmd.type);
                  applyProps(m, cmd.props as Record<string, unknown>);
                }
                mirrors.set(cmd.id, m);
                break;
              }
              case "update": {
                const m = resolve(cmd.id);
                if (m.kind === "#text") {
                  replaceMirrorText(m, textValue(cmd.props));
                } else {
                  applyProps(m, cmd.props as Record<string, unknown>);
                }
                break;
              }
              case "insert":
              case "move": {
                const p = resolveParent(cmd.parent);
                const before = cmd.before === null ? null : resolve(cmd.before);
                insertMirrorNode(p, resolve(cmd.id), before);
                break;
              }
              case "remove": {
                removeMirrorNode(resolveParent(cmd.parent), resolve(cmd.id));
                break;
              }
              case "destroy": {
                mirrors.delete(cmd.id);
                break;
              }
            }
          }
        },
        abort() {},
      };
    },
    getPublicInstance(container, id) {
      return container.mirrors.get(id) ?? null;
    },
  };
}

export function mountOctaneRoot(
  comp: UniversalComponent<Record<string, never>>,
  root: MirrorNode,
): UniversalRoot {
  const container: FlatContainer = {
    root,
    mirrors: new Map(),
  };
  const uroot = createUniversalRoot<FlatContainer, MirrorNode>(container, createFlatDriver());
  const attempt = uroot.render(comp, {});
  if (attempt.status === "suspended") {
    attempt.abort();
    throw new Error("Octane render suspended");
  }
  return uroot;
}
