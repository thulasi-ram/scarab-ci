// Clock times for matching a Run or a step against an outside log, alert or
// message: the time of day in the browser's zone with the zone named, for
// example `14:03:12 IST`. A time from an earlier day also carries its date
// (`7 Dec 23:58:01 IST`), which stays unambiguous in a log search where
// "Yesterday" does not. Where the locale has no abbreviation for the zone,
// `Intl` prints an offset such as `GMT+5:30`; that is shown as it comes.

type Opts = { now?: number; timeZone?: string; locale?: string };

function parts(ms: number, o: Intl.DateTimeFormatOptions, opts: Opts) {
  const f = new Intl.DateTimeFormat(opts.locale, { timeZone: opts.timeZone, ...o });
  const out: Record<string, string> = {};
  for (const p of f.formatToParts(ms)) out[p.type] = p.value;
  return out;
}

const dayKey = (ms: number, opts: Opts) => {
  const p = parts(ms, { year: "numeric", month: "numeric", day: "numeric" }, opts);
  return `${p.year}-${p.month}-${p.day}`;
};

/** `14:03:12 IST`, or `7 Dec 23:58:01 IST` when `ms` is not on the current day in that zone. */
export function clockTime(ms: number, opts: Opts = {}): string {
  const t = parts(ms, { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23", timeZoneName: "short" }, opts);
  const time = `${t.hour}:${t.minute}:${t.second} ${t.timeZoneName}`;
  if (dayKey(ms, opts) === dayKey(opts.now ?? Date.now(), opts)) return time;
  const d = parts(ms, { day: "numeric", month: "short" }, { ...opts, locale: "en-GB" });
  return `${d.day} ${d.month} ${time}`;
}

/** Hover text: the UTC instant, exact enough to paste into a log query, and the full local date. */
export function clockTitle(ms: number, opts: Opts = {}): string {
  const full = new Intl.DateTimeFormat(opts.locale, { timeZone: opts.timeZone, dateStyle: "full" }).format(ms);
  return `${new Date(ms).toISOString()} (UTC) · ${full}`;
}
