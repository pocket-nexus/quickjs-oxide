import {
  OCTANE_RENDERER_ID,
  defineUniversalComponent,
  universalPlan,
  universalValue,
} from "./renderer";

export const RENDERER_ALIAS = "@oxide-bench/octane-renderer";

function makePrimitive(tag: "view" | "text"): (props: { class?: string; key?: number | string; children?: any }) => any {
  const plan = universalPlan(OCTANE_RENDERER_ID, {
    kind: "host",
    type: tag,
    propsSlot: 0,
    children: [{ kind: "slot", slot: 1 }],
  });
  return defineUniversalComponent(
    OCTANE_RENDERER_ID,
    (props: Record<string, unknown>) =>
      universalValue(plan, [{ class: props.class ?? props.className }, props.children]),
    { module: RENDERER_ALIAS },
  ) as any;
}

export const View = makePrimitive("view");
export const Text = makePrimitive("text");
