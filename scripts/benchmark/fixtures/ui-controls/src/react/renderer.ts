import Reconciler from "react-reconciler";
import { DiscreteEventPriority } from "react-reconciler/constants";
import type { ReactNode } from "react";
import {
  createMirrorElement,
  createMirrorText,
  insertMirrorNode,
  removeMirrorNode,
  replaceMirrorText,
  setMirrorClass,
  type MirrorNode,
} from "../shared";

let currentUpdatePriority = DiscreteEventPriority;

const hostConfig: Record<string, any> = {
  supportsMutation: true,
  supportsPersistence: false,
  supportsHydration: false,
  isPrimaryRenderer: true,
  warnsIfNotActing: false,

  createInstance(type: string, props: Record<string, unknown>) {
    const node = createMirrorElement(type);
    const cls = (props.class ?? props.className) as string | undefined;
    if (cls) setMirrorClass(node, cls);
    return node;
  },

  createTextInstance(text: string) {
    return createMirrorText(text);
  },

  appendInitialChild(parent: MirrorNode, child: MirrorNode) {
    insertMirrorNode(parent, child, null);
  },

  appendChild(parent: MirrorNode, child: MirrorNode) {
    insertMirrorNode(parent, child, null);
  },

  appendChildToContainer(container: MirrorNode, child: MirrorNode) {
    insertMirrorNode(container, child, null);
  },

  insertBefore(parent: MirrorNode, child: MirrorNode, beforeChild: MirrorNode) {
    insertMirrorNode(parent, child, beforeChild);
  },

  insertInContainerBefore(container: MirrorNode, child: MirrorNode, beforeChild: MirrorNode) {
    insertMirrorNode(container, child, beforeChild);
  },

  removeChild(parent: MirrorNode, child: MirrorNode) {
    removeMirrorNode(parent, child);
  },

  removeChildFromContainer(container: MirrorNode, child: MirrorNode) {
    removeMirrorNode(container, child);
  },

  commitUpdate(
    instance: MirrorNode,
    _type: string,
    oldProps: Record<string, unknown>,
    newProps: Record<string, unknown>,
  ) {
    const oldCls = (oldProps.class ?? oldProps.className ?? "") as string;
    const newCls = (newProps.class ?? newProps.className ?? "") as string;
    if (oldCls !== newCls) {
      setMirrorClass(instance, newCls);
    }
  },

  commitTextUpdate(textInstance: MirrorNode, _oldText: string, newText: string) {
    replaceMirrorText(textInstance, newText);
  },

  resetTextContent(instance: MirrorNode) {
    instance.textContent = "";
  },

  clearContainer(container: MirrorNode) {
    let cur = container.firstChild;
    while (cur) {
      const next = cur.nextSibling;
      removeMirrorNode(container, cur);
      cur = next;
    }
  },

  finalizeInitialChildren() {
    return false;
  },
  prepareForCommit() {
    return null;
  },
  resetAfterCommit() {},
  getRootHostContext() {
    return {};
  },
  getChildHostContext(ctx: unknown) {
    return ctx;
  },
  getPublicInstance(inst: MirrorNode) {
    return inst;
  },
  shouldSetTextContent() {
    return false;
  },
  scheduleTimeout: setTimeout,
  cancelTimeout: clearTimeout,
  noTimeout: -1,
  supportsMicrotasks: true,
  scheduleMicrotask: queueMicrotask,
  setCurrentUpdatePriority(newPriority: number) {
    currentUpdatePriority = newPriority;
  },
  getCurrentUpdatePriority() {
    return currentUpdatePriority;
  },
  resolveUpdatePriority() {
    return currentUpdatePriority || DiscreteEventPriority;
  },
  getCurrentEventPriority() {
    return DiscreteEventPriority;
  },
  detachDeletedInstance() {},
  maySuspendCommit() {
    return false;
  },
  preloadInstance() {
    return true;
  },
  startSuspendingCommit() {},
  suspendInstance() {},
  waitForCommitToBeReady() {
    return null;
  },
  NotPendingTransition: null,
  HostTransitionContext: {
    $$typeof: Symbol.for("react.context"),
    _currentValue: null,
    _currentValue2: null,
    _threadCount: 0,
    Provider: null,
    Consumer: null,
  },
  resetFormInstance() {},
  requestPostPaintCallback() {},
  shouldAttemptEagerTransition() {
    return false;
  },
  trackSchedulerEvent() {},
  resolveEventType() {
    return null;
  },
  resolveEventTimeStamp() {
    return -1.1;
  },
};

const reconciler = Reconciler(hostConfig as any);

export function createReactRoot(container: MirrorNode) {
  const fiberRoot = (reconciler as any).createContainer(
    container,
    1, // ConcurrentRoot
    null,
    false,
    null,
    "",
    (err: unknown) => {
      throw err;
    },
    null,
  );
  return {
    renderSync(element: ReactNode) {
      (reconciler as any).flushSyncFromReconciler(() => {
        reconciler.updateContainer(element, fiberRoot, null, () => {});
      });
      if (typeof (reconciler as any).flushSyncWork === "function") {
        (reconciler as any).flushSyncWork();
      }
    },
    unmount() {
      (reconciler as any).flushSyncFromReconciler(() => {
        reconciler.updateContainer(null, fiberRoot, null, () => {});
      });
    },
  };
}
