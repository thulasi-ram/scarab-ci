// A repository's Environments tab: one table, a row per Environment: the
// rules a deploy from this project meets (the server's `effective` block,
// never merged here), what this project adds, and a link to its runs there. A
// row expands to set the org's rules beside the ones in force here, with the
// dialog that adds this project's own (TightenDialog). The project can only
// tighten; the org's rules, who may deploy and any privileges are an org
// admin's, under Settings › Environments. Which rows are open lives in this
// component only, not the URL.
import { createResource, createSignal, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import { deleteEnvironmentOverlay, listEnvironments, type ProjectEnvironment } from "../api/client";
import { overlayAdds } from "../environment-rules";
import { nameBeside, shownName } from "../org-environments";
import { approversCell, deploySentence, refsCell, repoChip, ruleDiff, waitCell } from "../repo-environments";
import { me } from "../session";
import { administers, orgHref } from "../settings-nav";
import ConfirmDestructive from "./ConfirmDestructive";
import { Segments } from "./EnvironmentRules";
import Icon from "./Icon";
import TightenDialog from "./TightenDialog";

export default function RepoEnvironments(props: { org: string; repo: string }) {
  const [envs, { refetch }] = createResource(
    () => ({ org: props.org, repo: props.repo }),
    ({ org, repo }) => listEnvironments(org, repo),
  );
  const [tightening, setTightening] = createSignal<ProjectEnvironment | null>(null);
  const [open, setOpen] = createSignal<ReadonlySet<string>>(new Set());
  const toggle = (name: string) =>
    setOpen((prev) => {
      const next = new Set(prev);
      if (!next.delete(name)) next.add(name);
      return next;
    });

  return (
    <Show when={envs.latest || !envs.loading} fallback={<p class="empty">loading…</p>}>
      <Show when={!envs.error} fallback={<p class="error">Could not load environments.</p>}>
        <Show
          when={(envs()?.length ?? 0) > 0}
          fallback={
            <p class="empty">
              {props.repo} may not deploy into any environment yet.{" "}
              <Show
                when={administers(me(), props.org)}
                fallback={`An admin of ${props.org} creates them and picks the projects that may use each.`}
              >
                Create one, or let it use one, under{" "}
                <A href={orgHref(props.org, "environments")}>Environments of {props.org}</A>.
              </Show>
            </p>
          }
        >
          <div class="panel envt-panel">
            <div class="envt-scroll">
              <table class="envt envt-fit" aria-label="Environments">
                <thead>
                  <tr>
                    <th scope="col">Environment</th>
                    <th scope="col" class="wide-col">Approvers</th>
                    <th scope="col" class="wide-col">Refs</th>
                    <th scope="col" class="wide-col">Wait</th>
                    <th scope="col">This repo</th>
                    <th scope="col">Runs</th>
                  </tr>
                </thead>
                <tbody>
                  <For each={envs()}>
                    {(env) => (
                      <EnvRow
                        org={props.org}
                        repo={props.repo}
                        env={env}
                        expanded={open().has(env.name)}
                        onToggle={() => toggle(env.name)}
                        onTighten={() => setTightening(env)}
                        onChanged={() => void refetch()}
                      />
                    )}
                  </For>
                </tbody>
              </table>
            </div>
          </div>
          <Show when={tightening()}>
            {(env) => (
              <TightenDialog
                org={props.org}
                repo={props.repo}
                env={env()}
                onClose={() => setTightening(null)}
                onSaved={() => void refetch()}
              />
            )}
          </Show>
        </Show>
      </Show>
    </Show>
  );
}

// One Environment's row and, when expanded, its detail row under it.
function EnvRow(props: {
  org: string;
  repo: string;
  env: ProjectEnvironment;
  expanded: boolean;
  onToggle: () => void;
  onTighten: () => void;
  onChanged: () => void;
}) {
  const [removing, setRemoving] = createSignal(false);
  const detailId = () => `envt-detail-${props.env.name}`;
  const approvers = () => approversCell(props.env);
  const wait = () => waitCell(props.env.effective);
  const chip = () => repoChip(props.env);
  const onKey = (e: KeyboardEvent) => {
    // Only the row itself: Enter on the Runs link follows the link.
    if (e.target !== e.currentTarget) return;
    if (e.key === "Enter" || e.key === " ") {
      e.preventDefault();
      props.onToggle();
    }
  };

  return (
    <>
      <tr
        class="envt-row"
        tabindex="0"
        aria-expanded={props.expanded}
        aria-controls={props.expanded ? detailId() : undefined}
        onClick={props.onToggle}
        onKeyDown={onKey}
      >
        <td class="envt-wrap">
          <div class="envt-who">
            <span class="envt-chev" aria-hidden="true">
              <Icon icon={props.expanded ? "chevron-down" : "chevron-right"} size={14} />
            </span>
            {/* The name once; the name pipelines use is in the detail and the
                tooltip. */}
            <span
              class="envt-name"
              classList={{ "envt-mono": nameBeside(props.env) === null }}
              title={nameBeside(props.env) ? `Pipelines name it ${props.env.name}` : undefined}
            >
              {shownName(props.env)}
            </span>
          </div>
        </td>
        <td class="wide-col" title={approvers().problem}>
          <Show when={approvers().problem} fallback={approvers().text}>
            <span class="envt-repo warn">
              <Icon icon="alert-triangle" size={13} /> {approvers().text}
            </span>
          </Show>
        </td>
        <td class="envt-mono envt-wrap wide-col">{refsCell(props.env.effective.allowed_ref_layers)}</td>
        <td class="wide-col" title={wait().title}>{wait().text}</td>
        <td>
          <Show when={chip()} fallback={<span class="envt-quiet">—</span>}>
            {(c) => (
              <span class="envt-repo" classList={{ warn: c().warn }}>
                <Show when={c().warn}>
                  <Icon icon="alert-triangle" size={13} />
                </Show>
                {c().text}
              </span>
            )}
          </Show>
        </td>
        <td>
          <A
            class="envt-link"
            href={`/${props.org}/${props.repo}?env=${encodeURIComponent(props.env.name)}`}
            aria-label={`Runs in ${shownName(props.env)}`}
            onClick={(e) => e.stopPropagation()}
          >
            View runs
          </A>
        </td>
      </tr>
      <Show when={props.expanded}>
        <tr class="envt-detail" id={detailId()}>
          <td colspan="6">
            <p class="envt-sentence">
              <Segments of={deploySentence(props.env)} />
            </p>
            <Show when={approvers().problem}>{(why) => <p class="envt-note">{why()}</p>}</Show>
            <Show when={nameBeside(props.env)}>
              <p class="envt-pname">
                Pipelines name it <span class="envt-mono">{props.env.name}</span>.
              </p>
            </Show>
            <Show when={!props.env.eligible}>
              <p class="envt-note">An org admin withdrew this repo. Its own rules stay until removed.</p>
            </Show>
            {/* Side by side, like a split diff: the org's rules on the left,
                the rules in force here on the right; a rule this repo
                changed is marked + and shaded. */}
            <div class="envt-diff-scroll">
              <table class="envt-diff">
                <thead>
                  <tr>
                    <th scope="col">
                      <span class="sr-only">Rule</span>
                    </th>
                    <th scope="col">Org</th>
                    <th scope="col">In force here</th>
                  </tr>
                </thead>
                <tbody>
                  <For each={ruleDiff(props.env)}>
                    {(r) => {
                      const mono = (v: string) => r.mono && v !== "none" && v !== "Any";
                      return (
                        <tr classList={{ changed: r.changed }}>
                          <th scope="row">{r.rule}</th>
                          <td classList={{ "envt-mono": mono(r.org) }}>{r.org}</td>
                          <td class="envt-diff-now">
                            <span class="envt-diff-mark" aria-hidden="true">
                              {r.changed ? "+" : ""}
                            </span>
                            <Show when={r.changed}>
                              <span class="sr-only">changed by this repo: </span>
                            </Show>
                            <span classList={{ "envt-mono": mono(r.now) }}>{r.now}</span>
                          </td>
                        </tr>
                      );
                    }}
                  </For>
                </tbody>
              </table>
            </div>
            <Show when={props.env.eligible || props.env.overlay}>
              <div class="envt-actions">
                <button class="btn btn-ghost envt-btn" type="button" onClick={props.onTighten}>
                  {props.env.overlay ? "Edit this repo's rules" : "Add rules for this repo"}
                </button>
                <Show when={props.env.overlay}>
                  <button class="btn btn-danger envt-btn" type="button" onClick={() => setRemoving(true)}>
                    Remove
                  </button>
                </Show>
              </div>
            </Show>
          </td>
        </tr>
      </Show>
      <Show when={removing()}>
        <ConfirmDestructive
          eyebrow={`${props.org}/${props.repo} · environments`}
          title={`Remove ${props.repo}'s rules on ${props.env.name}?`}
          purpose="Its deploys there meet the org's rules alone."
          name={props.env.name}
          confirmLabel="Remove rules"
          busyLabel="Removing rules…"
          onConfirm={async () => {
            await deleteEnvironmentOverlay(props.org, props.env.name, props.repo, props.env.overlay_etag);
            props.onChanged();
          }}
          onClose={() => setRemoving(false)}
        >
          <Show when={props.env.overlay}>
            {(o) => (
              <p>
                <Segments of={overlayAdds(o())} />.
              </p>
            )}
          </Show>
        </ConfirmDestructive>
      </Show>
    </>
  );
}
