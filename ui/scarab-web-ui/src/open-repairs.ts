// The Diagnoses of the org whose settings are in view, read once for the page:
// the sidebar counts the open ones beside Repairs, and the Repairs section
// lists them.
import { createResource, createSignal } from "solid-js";
import { listDiagnoses } from "./api/client";

const [org, watchDiagnoses] = createSignal<string | null>(null);
const [diagnoses, { refetch: refetchDiagnoses }] = createResource(org, listDiagnoses);

/** How many Diagnoses of the watched org wait for a Repair; 0 while loading
 *  and when they could not be read. */
export function openRepairs(): number {
  if (diagnoses.error) return 0;
  return diagnoses.latest?.open.length ?? 0;
}

export { diagnoses, refetchDiagnoses, watchDiagnoses };
