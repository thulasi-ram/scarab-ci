// The Run page header's facts, each under its label (Body, muted) with its
// value in Mono: what started the Run, the commit, the author when known, a
// deploy Run's Environment, when it started and how long it ran, and the
// Run's ID, which copies on click. They wrap as whole facts; on a phone they
// form two columns, and the long ones (the trigger, the Environment, the ID)
// take both.
import { createSignal, onCleanup, Show } from "solid-js";
import type { RunStatus } from "../api/client";
import { duration, relTime } from "../fmt";
import { clockTime, clockTitle } from "../fmt-time";
import { forgeCommitUrl, forgePrUrl } from "../forge";
import { kindFirst } from "../run-row";
import Icon from "./Icon";
import { TriggerFrom } from "./RunRow";

/** The trigger event the Run's first event recorded. */
export type RunTrigger = { kind?: string; actor?: string; branch?: string; ref?: string; sha?: string; pr?: number };

export default function RunFacts(props: {
  runId: string;
  run: Pick<RunStatus, "environment" | "origin_pr_base" | "trigger_title">;
  trigger: RunTrigger | null;
  /** A pull request Run's head branch, when known. */
  head: string | null;
  repoUrl: string | null | undefined;
  startedAt: number | null;
  finishedAt: number | null;
  /** The Run is live and its latest version is in view: the time ticks. */
  live: boolean;
}) {
  const t = () => props.trigger;
  const [copied, setCopied] = createSignal(false);
  let copiedTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(copiedTimer));
  async function copyRunId() {
    try {
      await navigator.clipboard?.writeText(props.runId);
      setCopied(true);
      clearTimeout(copiedTimer);
      copiedTimer = setTimeout(() => setCopied(false), 2000);
    } catch {
      /* the clipboard refused; the id is on screen to select */
    }
  }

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
      <Show when={t()?.actor}>
        {(who) => (
          <div class="rh-fact">
            <dt>Author</dt>
            <dd>{who()}</dd>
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
          <dd title={clockTitle(props.startedAt!)}>
            {clockTime(props.startedAt!)} <span class="subtle">· {relTime(props.startedAt!)}</span>
          </dd>
        </div>
        <Show when={props.finishedAt}>
          <div class="rh-fact">
            <dt>Finished</dt>
            <dd title={clockTitle(props.finishedAt!)}>
              {clockTime(props.finishedAt!)} <span class="subtle">· {relTime(props.finishedAt!)}</span>
            </dd>
          </div>
        </Show>
        <div class="rh-fact">
          <dt>{props.finishedAt ? "Ran for" : "Running for"}</dt>
          <dd classList={{ live: props.live && !props.finishedAt }}>
            {duration(props.startedAt!, props.finishedAt ?? Date.now())}
          </dd>
        </div>
      </Show>
      <div class="rh-fact wide">
        <dt>Run ID</dt>
        <dd>
          <button
            type="button"
            class="rh-id"
            title="Copy run ID"
            aria-label={`Copy run ID ${props.runId}`}
            onClick={() => void copyRunId()}
          >
            {props.runId}
            <Icon icon={copied() ? "check" : "copy"} size={12} />
          </button>
          <span class="sr-only" role="status">
            {copied() ? "Run ID copied" : ""}
          </span>
        </dd>
      </div>
    </dl>
  );
}
