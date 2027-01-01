// The Run pipeline page: the repository's pipelines on the left, and on the
// right the one that is picked, with where it starts, its steps and its
// inputs. One ref threads through: the list and the form are read at it, and
// the dispatch names it with the commit the form was read at, so the form and
// the run see the same file. The form is not read at the list's commit: what
// an Environment asks of a run depends on the branch or tag it starts from.
//
// The list opens on the pipeline the viewer ran last, and the branch on the
// repository's default. What was typed for a pipeline is kept while the page
// is open, when another pipeline or another branch is picked, except for
// secrets. Ctrl or Cmd+Enter starts the run.
import { createEffect, createMemo, createResource, createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { useLocation, useParams } from "@solidjs/router";
import {
  filePrefill,
  getRun,
  listPipelines,
  listRefs,
  recentPipelineRuns,
  relaunchParams,
  type PipelineCatalog,
} from "../api/client";
import BusyButton, { useAction } from "../components/BusyButton";
import Dag from "../components/Dag";
import Doodle from "../components/Doodle";
import { MarkOptional } from "../components/Field";
import Icon from "../components/Icon";
import { HomeCrumb, RepoCrumb } from "../components/PageCrumbs";
import PipelineList from "../components/PipelineList";
import RefPicker, { type Listed } from "../components/RefPicker";
import {
  CarriedNotices,
  createRunForm,
  ReadAgain,
  ReasonField,
  RunFormBody,
  RunFormNotices,
  RunFormStatus,
  RunInput,
  type RunForm,
  type Typed,
} from "../components/RunForm";
import { dispatchRef, formRefTyped, type FormRef } from "../dispatch-request";
import { firstPicked, lastRunText, pipelineGroups, pipelineRows, type Picked, type PipelineRow } from "../pipeline-list";
import { plannedSteps, stepCount } from "../planned-steps";
import { refShown } from "../ref-picker";

const MAC = /Mac|iPhone|iPad/.test(navigator.platform);
const messageOf = (e: unknown) => (e instanceof Error ? e.message : String(e));

export default function RunPipeline() {
  const params = useParams();
  // "New run with these inputs" from a run that recorded nowhere to start
  // (a comment's run) comes here with its inputs left behind.
  const inputsNotCarried = !!(useLocation().state as { inputsNotCarried?: boolean } | undefined)?.inputsNotCarried;
  const org = () => params.org!;
  const repo = () => params.repo!;
  const here = () => ({ org: org(), repo: repo() });

  const [listed] = createResource(here, (k) =>
    listRefs(k.org, k.repo).then(
      (r): Listed => r,
      (e: unknown): Listed => ({ refs: [], defaultBranch: null, error: messageOf(e) }),
    ),
  );
  const [recent] = createResource(here, (k) => recentPipelineRuns(k.org, k.repo));

  // Start on the default branch once the refs call answers. A forge that
  // cannot name it, or a list that cannot be read, starts at `HEAD`, which
  // the forge resolves to the default branch.
  const [ref, setRef] = createSignal<string>();
  createEffect(() => {
    const r = listed();
    if (r && ref() === undefined) setRef(r.defaultBranch ? `refs/heads/${r.defaultBranch}` : "HEAD");
  });

  const [catalog] = createResource(ref, (r) => listPipelines(org(), repo(), r));
  // The last catalog that was read, with the ref it was read at: the page
  // keeps showing it while another ref is read.
  const [shown, setShown] = createSignal<PipelineCatalog & { ref: string; at: FormRef }>();
  createEffect(() => {
    if (catalog.loading || catalog.error || !catalog()) return;
    const r = ref()!;
    setShown({ ...catalog()!, ref: r, at: formRefTyped(r, listed()?.refs ?? []) });
  });
  const failed = () => (catalog.error ? messageOf(catalog.error) : null);

  const all = createMemo(() => pipelineRows(shown()?.pipelines ?? [], recent() ?? null));
  const [picked, setPicked] = createSignal<Picked | null>(null);
  // Nothing is drawn until the recent runs are in too, so the list does not
  // move under the pointer.
  const ready = () => !!shown() && !recent.loading;
  createEffect(() => {
    if (ready() && !picked()) setPicked(firstPicked(pipelineGroups(all().rows, recent() ?? null, "")));
  });
  const row = () => all().rows.find((r) => r.entry.name === picked()?.name);
  const pickedName = createMemo(() => row()?.entry.name);

  // What was typed, by pipeline, for when it is picked again.
  const typed = new Map<string, Typed>();
  const [form, setForm] = createSignal<RunForm>();

  let main!: HTMLElement;
  const pick = (p: Picked) => {
    setPicked(p);
    // One column: the form is under the list, out of view.
    if (window.matchMedia?.("(max-width: 860px)").matches) main.scrollIntoView({ block: "start" });
  };

  const waiting = () => catalog.loading || !!failed();
  const canRun = () => !waiting() && !!form()?.canRun();
  onMount(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Enter" || !(e.metaKey || e.ctrlKey) || document.querySelector(".dlg, .cmdk")) return;
      e.preventDefault();
      if (canRun()) void form()!.submit();
    };
    document.addEventListener("keydown", onKey);
    onCleanup(() => document.removeEventListener("keydown", onKey));
  });

  return (
    <section class="page">
      <Doodle icon="rocket" size={230} rotate={12} opacity={0.16} top="52px" right="48px" />

      <div class="run-head">
        <h1 class="crumb-head rp-crumbs">
          <HomeCrumb size={20} sepClass="crumb-head-sep" />
          <RepoCrumb org={org()} repo={repo()} link />
          <Icon icon="chevron-right" size={20} class="crumb-head-sep" />
          <span class="crumb-head-title">Run pipeline</span>
        </h1>
      </div>

      <Show when={inputsNotCarried}>
        <div class="rp-notes">
          <p class="rpd-notice">
            <Icon icon="info" size={13} />
            <span>The run you came from recorded no branch, tag or commit to start from, so its
            inputs are not carried over. Pick a pipeline and fill them in.</span>
          </p>
        </div>
      </Show>

      <div class="rp-cols">
        <Show
          when={ready()}
          fallback={
            <section class="rp-list" aria-label="Pipelines">
              <Show when={!failed()} fallback={<p class="rp-none">No pipelines to show.</p>}>
                <p class="rp-none" role="status">Reading the pipelines…</p>
              </Show>
            </section>
          }
        >
          <PipelineList
            repo={`${org()}/${repo()}`}
            rows={all().rows}
            unreadable={all().unreadable}
            recent={recent() ?? null}
            picked={picked()}
            onPick={pick}
          />
        </Show>

        <section class="rp-main" aria-label="Run" ref={main}>
          <div class="rp-head">
            <div class="rp-what">
              <h2 class="rp-name">{picked()?.name ?? (ready() ? "No pipeline to run" : "\u00a0")}</h2>
              <p class="rp-last">{row() ? lastRunText(row()!) : "\u00a0"}</p>
            </div>
            <RefPicker
              value={ref() ?? "HEAD"}
              listed={listed()}
              own={recent()?.your_refs ?? []}
              onPick={setRef}
            />
            <Show when={picked()}>
              <BusyButton
                type="button"
                class="btn btn-primary rp-run"
                busy={!!form()?.submitting()}
                busyLabel="Starting…"
                disabled={!canRun() && !form()?.submitting()}
                aria-label={form()?.submitting() ? undefined : `Run ${picked()!.name}`}
                aria-keyshortcuts="Control+Enter Meta+Enter"
                onClick={() => void form()?.submit()}
              >
                <Icon icon="play" size={14} />
                <span class="rp-run-name">Run {picked()!.name}</span>
                <span class="rp-key" aria-hidden="true">{MAC ? "⌘↵" : "Ctrl ↵"}</span>
              </BusyButton>
            </Show>
          </div>

          <Show when={failed()}>
            {(e) => (
              <p class="error rp-failed" role="alert">
                Could not read the pipelines at <span class="mono">{refShown(ref()!).text}</span>: {e()}
              </p>
            )}
          </Show>
          <Show when={!failed() && ready() && !row()}>
            <p class="rp-none">
              <Show
                when={picked()}
                fallback={
                  <>
                    No pipeline at <span class="mono">{refShown(shown()!.ref).text}</span> can be started by hand. A
                    pipeline file with <code>on: manual</code> shows here.
                  </>
                }
              >
                There is no pipeline {picked()!.name} at <span class="mono">{refShown(shown()!.ref).text}</span> that
                can be started by hand. Pick another pipeline, or another branch.
              </Show>
            </p>
          </Show>
          <Show when={!failed() && ready() && pickedName()} keyed>
            {(name) => (
              <RunPane
                org={org()}
                repo={repo()}
                row={all().rows.find((r) => r.entry.name === name)!}
                catalog={shown()!}
                reading={catalog.loading}
                typed={typed.get(name)}
                onForm={setForm}
                onLeave={(t) => typed.set(name, t)}
              />
            )}
          </Show>
        </section>
      </div>
    </section>
  );
}

/** One pipeline's steps and inputs. */
function RunPane(props: {
  org: string;
  repo: string;
  row: PipelineRow;
  catalog: { ref: string; sha: string; at: FormRef };
  /** Another ref is being read. */
  reading: boolean;
  typed: Typed | undefined;
  onForm: (f: RunForm | undefined) => void;
  onLeave: (t: Typed) => void;
}) {
  const form = createRunForm({
    get org() {
      return props.org;
    },
    get repo() {
      return props.repo;
    },
    pipeline: props.row.entry.name,
    get gitRef() {
      return dispatchRef(props.catalog.at, props.catalog.sha);
    },
    get refName() {
      return refShown(props.catalog.ref).text;
    },
    get at() {
      return props.catalog.at;
    },
    prefill: props.typed?.values,
    secretsToRetype: props.typed?.secrets,
    reason: props.typed?.reason,
  });
  props.onForm(form);
  onCleanup(() => {
    props.onLeave(form.typed());
    props.onForm(undefined);
  });

  const steps = createMemo(() => {
    const i = form.ifaceValue();
    return i ? plannedSteps(i) : [];
  });
  const inputs = () => form.ifaceValue()?.inputs ?? [];

  const last = () => props.row.runs[0];
  const fillIn = useAction(async () => {
    const run = await getRun(last()!.id);
    form.fillFrom(relaunchParams(run), filePrefill(run));
  });

  return (
    <div class="rp-pane" classList={{ reading: props.reading }}>
      <div class="rp-notes">
        <RunFormStatus form={form} error={(e) => <p class="error" role="alert">{e}</p>} />
        <ReadAgain form={form} />
        <RunFormNotices form={form} pickAnother="pick a branch or tag above" />
      </div>
      <RunFormBody form={form} otherRef="Pick another branch, tag or commit above, or another pipeline.">
        <Show when={steps().length > 0}>
          <section class="rp-steps" aria-label="What will run">
            <div class="rp-sub">
              <h3>What will run</h3>
              <span class="rp-n">{stepCount(steps())}</span>
              <span class="sp" />
              <span class="mono rp-sha" title="The commit the run starts at">
                <Icon icon="git-commit-horizontal" size={13} />
                {form.ifaceValue()!.sha.slice(0, 7)}
              </span>
            </div>
            <div class="rp-graph">
              <Dag planned steps={steps()} />
            </div>
          </section>
        </Show>
        <section class="rp-card" aria-label="Inputs">
          <div class="rp-sub">
            <h3>Inputs</h3>
            <span class="sp" />
            <Show when={inputs().length > 0 && last()}>
              {(r) => (
                <BusyButton
                  type="button"
                  class="rp-link"
                  busy={fillIn.busy()}
                  busyLabel="Filling in…"
                  onClick={() => void fillIn.run()}
                >
                  Fill in from {r().run_number != null ? `run #${r().run_number}` : "the last run"}
                </BusyButton>
              )}
            </Show>
          </div>
          <Show when={fillIn.failure()}>
            {(e) => <p class="error rp-failed" role="alert">Could not read that run's inputs: {e()}</p>}
          </Show>
          <div class="rp-notes">
            <CarriedNotices form={form} />
          </div>
          <MarkOptional.Provider value={true}>
            <div class="rp-fields">
              <For each={inputs()} fallback={<p class="rp-none">This pipeline takes no inputs.</p>}>
                {(s) => <RunInput form={form} spec={s} />}
              </For>
              <ReasonField form={form} label="Reason" placeholder="Shown as the run’s title" />
            </div>
          </MarkOptional.Provider>
        </section>
      </RunFormBody>
    </div>
  );
}
