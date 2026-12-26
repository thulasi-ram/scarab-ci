// Org-level Environments: the Settings section where an org admin runs the
// places deploys land in. Each Environment has:
//
//   - its display name (what lists and headings show; the name, which
//     pipelines use, is fixed) and its description;
//   - its BASELINE protection rules, which every project's Deploy Runs obey;
//   - its ELIGIBILITY: all projects, or project-name patterns. An empty list
//     admits no project: eligibility starts closed;
//   - per-project PRIVILEGE GRANTS (image digests, raw k8s_overlay), granted
//     to one project, never to the Environment as a whole.
//
// This section is the list and the way to create one: New environment, top
// right, opens a dialog for its name. Each row's name opens the Environment's
// manage page (`…/environments/<name>/manage`, routes/EnvironmentPage.tsx,
// git-bug c11abc5), which holds every change to it.
//
// Someone who maintains environments of the org without administering it
// sees those alone, and creates none.
//
// Every server refusal (400/409) is shown verbatim: it is the answer to "why
// will this not save".
import { createResource, createSignal, For, Match, Show, Switch, type JSX } from "solid-js";
import { A, useNavigate } from "@solidjs/router";
import { listOrgEnvironments, putOrgEnvironment, type OrgEnvironment } from "../api/client";
import {
  eligibilityLabel,
  unprotectedBanner,
  unprotectedButOpen,
} from "../environment-overlays";
import {
  displayNameError,
  environmentHref,
  nameBeside,
  nameError,
  shownName,
  toPutBody,
} from "../org-environments";
import { approversCell, baselineAlone, refsCell, waitCell } from "../repo-environments";
import { relTime, absTime } from "../fmt";
import { me } from "../session";
import { administers, maintains } from "../settings-nav";
import { actorName } from "../security";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import { Field, Input } from "./Field";
import { ManagedPill } from "./ManagedByChart";
import PageAction from "./PageAction";

export default function OrgEnvironments(props: { org: string }) {
  const nav = useNavigate();
  const [epoch, setEpoch] = createSignal(0);
  const [environments] = createResource(
    () => ({ org: props.org, epoch: epoch() }),
    (k) => listOrgEnvironments(k.org),
  );
  const [creating, setCreating] = createSignal(false);

  // `null` is the server answering "no org-Environment store here", which is a
  // different sentence from "none registered".
  const unavailable = () => !environments.loading && !environments.error && environments() === null;
  // Someone who only maintains environments here sees those.
  const admin = () => administers(me(), props.org);
  const rows = () =>
    (environments() ?? []).filter((e) => admin() || maintains(me(), props.org, e.name));

  return (
    <>
      <Show when={admin() && !unavailable() && !environments.error}>
        <PageAction>
          <button class="btn btn-primary btn-sm" onClick={() => setCreating(true)}>
            <Icon icon="plus" size={14} /> New environment
          </button>
        </PageAction>
      </Show>
      <Switch fallback={<EnvironmentTable org={props.org} rows={rows()} />}>
        <Match when={environments.error}>
          <p class="error">Could not load the org's environments.</p>
        </Match>
        <Match when={environments.loading}>
          <p class="empty">loading…</p>
        </Match>
        <Match when={unavailable()}>
          <p class="empty">This server does not keep org-level environments.</p>
        </Match>
        <Match when={rows().length === 0}>
          <p class="empty">
            None yet. An environment is where deploys land: a pipeline's <span class="mono">environment:</span> is
            refused until one of that name exists here and lets the project use it.
          </p>
        </Match>
      </Switch>

      <Show when={creating()}>
        <CreateDialog
          org={props.org}
          taken={rows().map((e) => e.name)}
          onClose={() => setCreating(false)}
          onCreated={(name) => {
            setCreating(false);
            setEpoch((e) => e + 1);
            nav(environmentHref(props.org, name));
          }}
        />
      </Show>
    </>
  );
}

/** The Environments, a line each: the name opens its page, where every change
 *  is made. The rules read as they do on a repository's Environments tab. */
function EnvironmentTable(props: { org: string; rows: OrgEnvironment[] }) {
  return (
    <>
      <Show when={unprotectedBanner(props.rows)}>
        {(w) => (
          <p class="tok-warn env-warn" role="status">
            <Icon icon="alert-triangle" size={14} /> {w()}
          </p>
        )}
      </Show>
      <div class="panel envt-panel">
        <div class="envt-scroll">
          <table class="envt envt-org" aria-label="Environments">
            <thead>
              <tr>
                <th scope="col">Environment</th>
                <th scope="col">Approvers</th>
                <th scope="col">Refs</th>
                <th scope="col">Wait</th>
                <th scope="col">Projects</th>
                <th scope="col">Changed</th>
              </tr>
            </thead>
            <tbody>
              <For each={props.rows}>{(env) => <EnvironmentRow org={props.org} env={env} />}</For>
            </tbody>
          </table>
        </div>
      </div>
    </>
  );
}

function EnvironmentRow(props: { org: string; env: OrgEnvironment }) {
  const env = () => props.env;
  const rules = () => baselineAlone(env());
  const approvers = () => approversCell(rules());
  const wait = () => waitCell(rules().effective);
  const missing = () => (env().managed_by_chart?.waiting?.length ?? 0) > 0;
  return (
    <tr>
      <td>
        <A
          href={environmentHref(props.org, env().name)}
          class="envt-name envt-open"
          classList={{ "envt-mono": nameBeside(env()) === null }}
        >
          {shownName(env())}
        </A>
        <Show when={nameBeside(env())}>
          {(name) => (
            <span class="envt-beside mono" title="The name pipelines use">
              {name()}
            </span>
          )}
        </Show>
        <Show when={env().managed_by_chart}>{(m) => <ManagedPill managed={m()} />}</Show>
        <Show when={env().description}>
          <div class="envt-desc" title={env().description}>
            {env().description}
          </div>
        </Show>
      </td>
      <td title={approvers().problem}>
        <Switch fallback={approvers().text}>
          <Match when={missing()}>
            <Caution>Not found</Caution>
          </Match>
          <Match when={approvers().problem}>
            <Caution>{approvers().text}</Caution>
          </Match>
          <Match when={unprotectedButOpen(env())}>
            <Caution>No rules</Caution>
          </Match>
        </Switch>
      </td>
      <td class="envt-mono">{refsCell(rules().effective.allowed_ref_layers)}</td>
      <td title={wait().title}>{wait().text}</td>
      <td class="envt-projects" title={eligibilityLabel(env().eligibility)}>
        {eligibilityLabel(env().eligibility)}
      </td>
      <td title={`${actorName(env().updated_by)}, ${absTime(env().updated_at)}`}>{relTime(env().updated_at)}</td>
    </tr>
  );
}

const Caution = (props: { children: JSX.Element }) => (
  <span class="envt-repo warn">
    <Icon icon="alert-triangle" size={13} /> {props.children}
  </span>
);

/** Create an Environment: its name, display name and description. The name is
 *  fixed once it exists: it is the key every pipeline's `environment:` names.
 *  The rest is set on its manage page. */
function CreateDialog(props: {
  org: string;
  /** Names already registered: a create must not silently replace one. */
  taken: string[];
  onClose: () => void;
  onCreated: (name: string) => void;
}) {
  const [name, setName] = createSignal("");
  const [displayName, setDisplayName] = createSignal("");
  const [description, setDescription] = createSignal("");

  const nameProblem = () => {
    const n = name();
    if (props.taken.includes(n)) return `${n} is already registered. Open it to change it.`;
    return nameError(n);
  };
  const displayProblem = () => displayNameError(displayName());

  const create = useAction(async () => {
    const body = toPutBody({ displayName: displayName(), description: description() }).body;
    await putOrgEnvironment(props.org, name(), body);
    props.onCreated(name());
  });
  const saving = create.busy;
  const error = create.failure;

  return (
    <Modal
      eyebrow={`${props.org} · environments`}
      title="New environment"
      purpose="A place deploys land, under the name pipelines use for it."
      busy={saving()}
      onClose={props.onClose}
      after={{
        label: "After creating",
        value: "No rules yet, and no project may use it. Set both on its page.",
      }}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={saving()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={saving()}
            busyLabel="Creating environment…"
            disabled={!!nameProblem() || !!displayProblem()}
            onClick={() => void create.run()}
          >
            Create environment
          </BusyButton>
        </>
      }
    >
      <Field
        id="new-env-name"
        label="Name"
        required
        help="Exactly the name pipelines use; case matters. It cannot be changed later."
        error={name() ? nameProblem() : null}
      >
        <Input mono autofocus placeholder="production, staging, prod-eu" value={name()} onValue={setName} />
      </Field>
      <Field
        id="new-env-display-name"
        label="Display name"
        help="What lists and headings show. Blank shows the name. Can be changed later."
        error={displayProblem()}
      >
        <Input placeholder="Production (EU)" value={displayName()} onValue={setDisplayName} />
      </Field>
      <Field id="new-env-description" label="Description">
        <Input placeholder="what lands here, who runs it" value={description()} onValue={setDescription} />
      </Field>
    </Modal>
  );
}
