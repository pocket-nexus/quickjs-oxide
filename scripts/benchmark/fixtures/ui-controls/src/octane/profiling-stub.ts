export function __profileBail(..._args: unknown[]): void {}
export function __profileBeginRender(..._args: unknown[]): null {
  return null;
}
export function __profileComponent<T>(component: T, ..._rest: unknown[]): T {
  return component;
}
export function __profileComponentSource(..._args: unknown[]): void {}
export function __profileEndRender(..._args: unknown[]): void {}
export function __profileHasComponentMetadata(..._args: unknown[]): boolean {
  return false;
}
export function __profileHook<T>(slot: T, ..._rest: unknown[]): T {
  return slot;
}
export function __profileResolveHook<T>(slot: T, ..._rest: unknown[]): T {
  return slot;
}
export function __profileSchedule(..._args: unknown[]): void {}
export function __profileTrackComponent(..._args: unknown[]): void {}

export const profiler = {
  start(_options?: unknown): void {},
  stop(): void {},
  clear(): void {},
  isActive(): boolean {
    return false;
  },
  exportTrace(): { events: never[] } {
    return { events: [] };
  },
  events(): never[] {
    return [];
  },
};
