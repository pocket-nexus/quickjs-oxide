/**
 * Self-contained ambient declarations for `bun:test` and Node built-ins used
 * strictly in test files so `tsc --noEmit` succeeds with zero external `@types/*`.
 */

interface ImportMeta {
  readonly url: string;
}

declare module "bun:test" {
  export function describe(name: string, fn: () => void): void;
  export function test(name: string, fn: () => void | Promise<void>): void;
  export function expect<T>(actual: T): {
    readonly not: {
      toBe(expected: unknown): void;
      toEqual(expected: unknown): void;
      toContain(item: unknown): void;
      toBeNull(): void;
      toThrow(matcher?: string | RegExp): void;
    };
    toBe(expected: T): void;
    toEqual(expected: unknown): void;
    toContain(item: unknown): void;
    toBeNull(): void;
    toBeGreaterThan(n: number): void;
    toBeGreaterThanOrEqual(n: number): void;
    toBeLessThan(n: number): void;
    toBeLessThanOrEqual(n: number): void;
    toBeInstanceOf(ctor: abstract new (...args: any[]) => any): void;
    toThrow(matcher?: string | RegExp): void;
  };
}

declare module "node:fs" {
  export function readdirSync(path: string): string[];
  export function readFileSync(path: string, encoding: "utf8"): string;
  export function statSync(path: string): { isDirectory(): boolean; isFile(): boolean };
}

declare module "node:path" {
  export function dirname(path: string): string;
  export function join(...paths: string[]): string;
}

declare module "node:url" {
  export function fileURLToPath(url: string): string;
}
