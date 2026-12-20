// Time formatting for machine timestamps (epoch millis). A control plane needs
// relative age at a glance and absolute time on hover, plus run durations.

export function relTime(ms: number): string {
  const d = Math.max(0, Date.now() - ms);
  const s = Math.round(d / 1000);
  if (s < 5) return "just now";
  if (s < 60) return `${s}s ago`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m}m ago`;
  const h = Math.round(m / 60);
  if (h < 24) return `${h}h ago`;
  return `${Math.round(h / 24)}d ago`;
}

/** Time until a future epoch-millis timestamp, the counterpart of `relTime`. */
export function untilTime(ms: number): string {
  const s = Math.round(Math.max(0, ms - Date.now()) / 1000);
  if (s < 5) return "now";
  if (s < 60) return `in ${s}s`;
  const m = Math.round(s / 60);
  if (m < 60) return `in ${m}m`;
  const h = Math.round(m / 60);
  if (h < 24) return `in ${h}h`;
  return `in ${Math.round(h / 24)}d`;
}

export function absTime(ms: number): string {
  return new Date(ms).toLocaleString();
}

/** A day as its date and short month (`18 Dec`). */
export function dayMonth(ms: number): string {
  return new Date(ms).toLocaleDateString(undefined, { day: "numeric", month: "short" });
}

/** Human duration between two epoch-millis timestamps. */
export function duration(fromMs: number, toMs: number): string {
  const s = Math.max(0, Math.round((toMs - fromMs) / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  const rs = s % 60;
  if (m < 60) return `${m}m${rs.toString().padStart(2, "0")}s`;
  const h = Math.floor(m / 60);
  return `${h}h${(m % 60).toString().padStart(2, "0")}m`;
}

// Clock times for matching a Run or a step against an outside log, alert or
// message: the time of day in the browser's zone with the zone named, for
// example `14:03:12 IST`. A time from an earlier day also carries its date
// (`7 Dec 23:58:01 IST`), which stays unambiguous in a log search where
// "Yesterday" does not. Where the locale has no abbreviation for the zone,
// `Intl` prints an offset such as `GMT+5:30`; that is shown as it comes.

export type ClockOpts = { now?: number; timeZone?: string; locale?: string };

function clockParts(ms: number, o: Intl.DateTimeFormatOptions, opts: ClockOpts) {
  const f = new Intl.DateTimeFormat(opts.locale, { timeZone: opts.timeZone, ...o });
  const out: Record<string, string> = {};
  for (const p of f.formatToParts(ms)) out[p.type] = p.value;
  return out;
}

const dayKey = (ms: number, opts: ClockOpts) => {
  const p = clockParts(ms, { year: "numeric", month: "numeric", day: "numeric" }, opts);
  return `${p.year}-${p.month}-${p.day}`;
};

/** `14:03:12 IST`, or `7 Dec 23:58:01 IST` when `ms` is not on the current day in that zone. */
export function clockTime(ms: number, opts: ClockOpts = {}): string {
  const t = clockParts(ms, { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23", timeZoneName: "short" }, opts);
  const time = `${t.hour}:${t.minute}:${t.second} ${t.timeZoneName}`;
  if (dayKey(ms, opts) === dayKey(opts.now ?? Date.now(), opts)) return time;
  const d = clockParts(ms, { day: "numeric", month: "short" }, { ...opts, locale: "en-GB" });
  return `${d.day} ${d.month} ${time}`;
}

/** Hover text: the UTC instant, exact enough to paste into a log query, and the full local date. */
export function clockTitle(ms: number, opts: ClockOpts = {}): string {
  const full = new Intl.DateTimeFormat(opts.locale, { timeZone: opts.timeZone, dateStyle: "full" }).format(ms);
  return `${new Date(ms).toISOString()} (UTC) · ${full}`;
}
