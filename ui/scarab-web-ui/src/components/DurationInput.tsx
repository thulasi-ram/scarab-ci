// A duration in a form: a number and its unit. The value in and out is
// seconds, as text, which is what the forms hold and check
// (duration-unit.ts).
import { createEffect, createSignal, on } from "solid-js";
import { DURATION_UNITS, joinDuration, splitDuration, type DurationUnit } from "../duration-unit";
import { Input, Select } from "./Field";

export default function DurationInput(props: {
  /** Seconds, as text; blank when unset. */
  value: string;
  onValue: (seconds: string) => void;
  /** The unit offered while the value is blank or 0. */
  unit?: DurationUnit;
  /** Names the unit's dropdown: "Unit of the wait". */
  unitLabel: string;
  placeholder?: string;
  disabled?: boolean;
}) {
  const fallback = props.unit ?? "minutes";
  const [shown, setShown] = createSignal(splitDuration(props.value, fallback));
  // What is typed stays in the unit it was typed in: 60 minutes does not turn
  // into 1 hour under the cursor. Only a value from outside (a discard, a
  // reload, a form filled as it opens) is split again.
  createEffect(
    on(
      () => props.value,
      (v) => {
        const s = shown();
        if (v !== joinDuration(s.amount, s.unit)) setShown(splitDuration(v, s.unit));
      },
    ),
  );
  const set = (amount: string, unit: DurationUnit) => {
    setShown({ amount, unit });
    props.onValue(joinDuration(amount, unit));
  };
  return (
    <div class="f-dur">
      <Input
        mono
        inputmode="numeric"
        class="f-num"
        value={shown().amount}
        placeholder={props.placeholder}
        disabled={props.disabled}
        onValue={(v) => set(v, shown().unit)}
      />
      <Select
        id=""
        aria-label={props.unitLabel}
        value={shown().unit}
        disabled={props.disabled}
        onValue={(u) => set(shown().amount, u as DurationUnit)}
      >
        {DURATION_UNITS.map((u) => (
          <option value={u}>{u}</option>
        ))}
      </Select>
    </div>
  );
}
