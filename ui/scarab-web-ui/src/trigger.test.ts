// What the Run page reads of a Run's trigger record. The records here have the
// server's shape (`{trigger: {event}, actor}`, the actor beside the trigger).
import { expect, it } from "vitest";
import { matrixEventsBody, retriesEventsBody, richEventsBody } from "./mock/rich-runs";
import { envGateEventsBody, eventsBody, fileRunEvents, gatesEventsBody, rejectedEventsBody } from "./mock/runs";
import { runTrigger } from "./trigger";

const event = (kind: string, more = {}) => ({ kind, repo: { owner: "acme", name: "web" }, sha: "3f9a1c2", ...more });
const log = (record: unknown) => [{ kind: "RunCreated" }, { kind: { Raw: { note: "x" } } }, { kind: { Raw: record } }];

it("reads the actor beside the trigger, and in the event of a manual start", () => {
  const push = log({ trigger: { event: event("push", { branch: "main", ref: "refs/heads/main" }) }, actor: "a.kim" });
  expect(runTrigger(push)).toMatchObject({ kind: "push", actor: "a.kim", branch: "main", owner: "acme" });
  const pr = log({ trigger: { event: event("pull_request", { number: 7, fork: false }) }, actor: "a.kim" });
  expect(runTrigger(pr)).toMatchObject({ kind: "pull_request", actor: "a.kim", pr: 7 });
  expect(runTrigger(log({ trigger: { event: event("manual", { actor: "m.diaz" }) } }))?.actor).toBe("m.diaz");
  // A schedule has no actor.
  expect(runTrigger(log({ trigger: { event: event("cron") } }))?.actor).toBeUndefined();
  expect(runTrigger([{ kind: "RunCreated" }])).toBeNull();
});

it("the mock Runs record the actor where the server does", () => {
  const bodies = [
    eventsBody,
    gatesEventsBody,
    rejectedEventsBody,
    envGateEventsBody,
    fileRunEvents("r", 0),
    richEventsBody,
    matrixEventsBody,
    retriesEventsBody,
  ];
  for (const body of bodies) {
    const { Raw } = JSON.parse(body.split("\n")[0]!.slice("data: ".length)).kind;
    expect(Raw.actor).toBeTruthy();
    const named = "actor" in Raw.trigger.event;
    expect(named).toBe(Raw.trigger.event.kind === "manual");
  }
});
