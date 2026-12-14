let flushCallback: (() => void) | undefined;

export function installVueFrameFlush(cb: () => void): void {
  flushCallback = cb;
}

export function flushVueUpdates(): void {
  flushCallback?.();
}
