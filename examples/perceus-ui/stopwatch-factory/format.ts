/**
 * Pure formatting helpers shared by views and transactions.
 */

/** Two-digit zero padding: `7` -> `"07"`. */
export function pad2(n: number): string {
  const v = Math.floor(Math.abs(n)) % 100;
  return v < 10 ? `0${v}` : `${v}`;
}

/** `HH:MM` wall-clock readout. */
export function formatClock(hour: number, minute: number): string {
  return `${pad2(hour)}:${pad2(minute)}`;
}

/** Chronograph readout `MM:SS.cc`. */
export function formatStopwatchMs(ms: number): string {
  const totalCs = Math.floor(Math.max(0, ms) / 10);
  const cs = totalCs % 100;
  const totalSec = Math.floor(totalCs / 100);
  const sec = totalSec % 60;
  const min = Math.floor(totalSec / 60);
  return `${pad2(min)}:${pad2(sec)}.${pad2(cs)}`;
}

/** Signed acceleration readout with two decimals: `-0.42g`. */
export function formatSignedG(v: number): string {
  const sign = v < 0 ? "-" : "+";
  const scaled = Math.round(Math.abs(v) * 100);
  const whole = Math.floor(scaled / 100);
  const frac = scaled % 100;
  return `${sign}${whole}.${frac < 10 ? `0${frac}` : `${frac}`}g`;
}

/** Wraps `value + delta` into `[0, size)`. */
export function wrap(value: number, delta: number, size: number): number {
  return (((value + delta) % size) + size) % size;
}

/** Clamps `value` into `[lo, hi]`. */
export function clamp(value: number, lo: number, hi: number): number {
  return Math.max(lo, Math.min(hi, value));
}
