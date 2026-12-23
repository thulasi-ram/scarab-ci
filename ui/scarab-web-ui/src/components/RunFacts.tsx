// The Run page header's facts, each under its label (Body, muted) with its
// value in Mono: what started the Run, the author when known, the commit, a
// deploy Run's Environment, when it started and how long it ran. One row on a
// grid, the trigger wider than the rest; a fact the Run does not have takes no
// column. On a narrow page they form two columns, and the long ones (the
// trigger, the Environment) take both. When the Run finished is on "Ran for",
// as its title and for screen readers; the Run's ID is in the ⋯ menu.
import { Show } from "solid-js";
import type { RunStatus } from "../api/client";
import { clockTime, clockTitle, duration } from "../fmt";
import ClockTime from "./ClockTime";
import { forgeCommitUrl, forgePrUrl } from "../forge";
import { kindFirst } from "../run-row";
import Icon from "./Icon";
import { TriggerFrom } from "./RunRow";

/** The trigger event the Run's first event recorded. */
export type RunTrigger = { kind?: string; actor?: string; branch?: string; ref?: string; sha?: string; pr?: number };

export default function RunFacts(props: {
  run: Pick<RunStatus, "environment" | "origin_pr_base" | "trigger_title">;
  trigger: RunTrigger | null;
  /** A pull request Run's head branch, when known. */
  head: string | null;
  repoUrl: string | null | undefined;
  startedAt: number | null;
  finishedAt: number | null;
  /** The Run is live and its latest version is in view: the time ticks. */
  live: boolean;
  /** The page's ticking clock. */
  now: number;
}) {
  const t = () => props.trigger;

  return (
    <dl class="rh-facts">
      <div class="rh-fact wide">
        <dt>Trigger</dt>
        <dd>
          <TriggerFrom
            class="rh-trig"
            kind={t()?.kind}
            line={kindFirst({
              kind: t()?.kind,
              ref: t()?.ref ?? t()?.branch,
              pr: t()?.pr,
              head: props.head,
              base: props.run.origin_pr_base,
              title: props.run.trigger_title,
            })}
            prUrl={forgePrUrl(props.repoUrl, t()?.pr)}
          />
        </dd>
      </div>
      <Show when={t()?.actor}>
        {(who) => (
          <div class="rh-fact">
            <dt>Author</dt>
            <dd>{who()}</dd>
          </div>
        )}
      </Show>
      <Show when={t()?.sha}>
        {(sha) => (
          <div class="rh-fact">
            <dt>Commit</dt>
            <dd>
              <Show when={forgeCommitUrl(props.repoUrl, sha())} fallback={<span class="sha">{sha().slice(0, 7)}</span>}>
                {(href) => (
                  <a class="sha" href={href()} target="_blank" rel="noopener noreferrer" title="commit on the forge">
                    {sha().slice(0, 7)}
                  </a>
                )}
              </Show>
            </dd>
          </div>
        )}
      </Show>
      <Show when={props.run.environment}>
        {(env) => (
          <div class="rh-fact wide">
            <dt>Environment</dt>
            <dd class="rh-env" title={`deploy run into ${env().name}`}>
              <Icon icon="rocket" size={12} />
              <span>{env().display_name ?? env().name}</span>
            </dd>
          </div>
        )}
      </Show>
      {/* Read through props, not a Show accessor: each poll of a live Run
          redraws the relative time and the duration. */}
      <Show when={props.startedAt != null}>
        <div class="rh-fact">
          <dt>Started</dt>
          <dd>
            <ClockTime ms={props.startedAt!} now={props.now} />
          </dd>
        </div>
        <div class="rh-fact">
          <dt>{props.finishedAt ? "Ran for" : "Running for"}</dt>
          <dd
            classList={{ live: props.live && !props.finishedAt }}
            title={props.finishedAt ? `Finished ${clockTime(props.finishedAt, { now: props.now })} (${clockTitle(props.finishedAt)})` : undefined}
          >
            {duration(props.startedAt!, props.finishedAt ?? Date.now())}
            <Show when={props.finishedAt}>
              <span class="sr-only">, finished {clockTime(props.finishedAt!, { now: props.now })}</span>
            </Show>
          </dd>
        </div>
      </Show>
    </dl>
  );
}
