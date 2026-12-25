// A duration as a number and a unit. The server stores seconds; nobody reads
// 86400 as a day, so the forms show the largest unit that holds the value
// without a remainder and send seconds back.

export type DurationUnit = "seconds" | "minutes" | "hours" | "days";

const SECONDS: Record<DurationUnit, number> = { seconds: 1, minutes: 60, hours: 3600, days: 86400 };

export const DURATION_UNITS: readonly DurationUnit[] = ["seconds", "minutes", "hours", "days"];

/** The whole number typed as `raw`, `undefined` when it is none. Digits only:
 *  `Number()` also reads `+2`, `1e2` and `0x10`, which no unit was applied to. */
export function wholeNumber(raw: string): number | undefined {
  const text = raw.trim();
  return /^\d+$/.test(text) ? Number(text) : undefined;
}

/** `seconds`, as the form holds it, split into the number and unit to show.
 *  Blank, 0 and text that is not a whole number keep `fallback`. */
export function splitDuration(seconds: string, fallback: DurationUnit): { amount: string; unit: DurationUnit } {
  const text = seconds.trim();
  const n = wholeNumber(text);
  if (!n) return { amount: text, unit: fallback };
  const unit = [...DURATION_UNITS].reverse().find((u) => n % SECONDS[u] === 0) ?? "seconds";
  return { amount: String(n / SECONDS[unit]), unit };
}

/** The seconds of `amount` `unit`. Text that is not a whole number is passed
 *  on as typed, so the form's own check refuses it. */
export function joinDuration(amount: string, unit: DurationUnit): string {
  const n = wholeNumber(amount);
  return n === undefined ? amount.trim() : String(n * SECONDS[unit]);
}
