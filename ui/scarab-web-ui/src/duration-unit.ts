// A duration as a number and a unit. The server stores seconds; nobody reads
// 86400 as a day, so the forms show the largest unit that holds the value
// without a remainder and send seconds back.

export type DurationUnit = "seconds" | "minutes" | "hours" | "days";

const SECONDS: Record<DurationUnit, number> = { seconds: 1, minutes: 60, hours: 3600, days: 86400 };

export const DURATION_UNITS: readonly DurationUnit[] = ["seconds", "minutes", "hours", "days"];

/** `seconds`, as the form holds it, split into the number and unit to show.
 *  Blank, 0 and text that is not a whole number keep `fallback`. */
export function splitDuration(seconds: string, fallback: DurationUnit): { amount: string; unit: DurationUnit } {
  const text = seconds.trim();
  const n = Number(text);
  if (!/^\d+$/.test(text) || n === 0) return { amount: text, unit: fallback };
  const unit = [...DURATION_UNITS].reverse().find((u) => n % SECONDS[u] === 0) ?? "seconds";
  return { amount: String(n / SECONDS[unit]), unit };
}

/** The seconds of `amount` `unit`. Text that is not a whole number is passed
 *  on as typed, so the form's own check refuses it. */
export function joinDuration(amount: string, unit: DurationUnit): string {
  const text = amount.trim();
  if (!/^\d+$/.test(text)) return text;
  return String(Number(text) * SECONDS[unit]);
}
