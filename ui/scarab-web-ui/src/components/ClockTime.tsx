// A time as the clock reads it in the browser's zone, with its age muted
// after it: `14:03:12 IST · 12m ago`. The hover gives the UTC instant and the
// full date. `now` is the page's ticking clock, so a page left open past
// midnight starts showing the date.
import { clockTime, clockTitle, relTime } from "../fmt";

export default function ClockTime(props: { ms: number; now?: number }) {
  return (
    <span title={clockTitle(props.ms)}>
      {clockTime(props.ms, { now: props.now })} <span class="subtle">· {relTime(props.ms)}</span>
    </span>
  );
}
