// What the More menu of an Environment's page opens: its name and description,
// a duplicate, and its deletion.
import { For, Show, createResource, createSignal } from "solid-js";
import { useNavigate } from "@solidjs/router";
import {
  deleteOrgEnvironment,
  duplicateOrgEnvironment,
  getOrgEnvironment,
  listOrgEnvironments,
  sendEnvironmentWrite,
  type DuplicateEnvironmentResult,
  type EnvironmentDeleteBlockers,
  type OrgEnvironment,
  type Tagged,
} from "../api/client";
import {
  blockerLines,
  cascadeDeleteLabel,
  copiedSummary,
  displayNameError,
  duplicateChecklist,
  environmentHref,
  environmentLabel,
  environmentsHref,
  planDetails,
  runSave,
  shownName,
  toDuplicateBody,
} from "../org-environments";
import BusyButton, { useAction } from "./BusyButton";
import ConfirmDestructive from "./ConfirmDestructive";
import { Field, Input } from "./Field";
import Modal, { ModalMessage } from "./Modal";

/** The display name and the description. The name pipelines use cannot be
 *  changed. */
export function DetailsDialog(props: {
  org: string;
  env: Tagged<OrgEnvironment>;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [displayName, setDisplayName] = createSignal(props.env.display_name ?? "");
  const [description, setDescription] = createSignal(props.env.description);
  const plan = () => planDetails(props.env, { displayName: displayName(), description: description() });
  const save = useAction(async () => {
    const refusal = await runSave(plan().writes ?? [], {
      etag: props.env.etag,
      // The write creates or replaces: asked first, so it does not bring back
      // an Environment another admin deleted since this page loaded.
      stillThere: async () => (await getOrgEnvironment(props.org, props.env.name)) !== null,
      send: (w, etag) => sendEnvironmentWrite(props.org, props.env.name, w, etag),
    });
    if (refusal !== null) throw new Error(refusal);
    props.onSaved();
  });
  return (
    <Modal
      eyebrow={`${props.org} · ${props.env.name}`}
      title="Name and description"
      busy={save.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={save.failure()}>{(why) => <ModalMessage>{why()}</ModalMessage>}</Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={save.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={save.busy()}
            busyLabel="Saving…"
            disabled={!plan().writes?.length}
            onClick={() => void save.run()}
          >
            Save
          </BusyButton>
        </>
      }
    >
      <Field
        label="Name"
        help={
          <>
            Pipelines use it in <span class="mono">environment:</span>. It is fixed: duplicate the environment to use
            another.
          </>
        }
      >
        <Input mono readOnly value={props.env.name} onValue={() => {}} />
      </Field>
      <Field
        id="env-display-name"
        label="Display name"
        help="Blank shows the name."
        error={displayNameError(displayName())}
      >
        <Input autofocus placeholder={props.env.name} value={displayName()} onValue={setDisplayName} />
      </Field>
      <Field id="env-description" label="Description">
        <Input placeholder="what lands here, who runs it" value={description()} onValue={setDescription} />
      </Field>
    </Modal>
  );
}

/** Delete the Environment, after its name is typed. A plain delete is refused
 *  while overlays, grants, secrets or cloud identities are held in it; the
 *  dialog then lists them and its button deletes them with the Environment. */
export function DeleteDialog(props: { org: string; name: string; onClose: () => void }) {
  const nav = useNavigate();
  const [blockers, setBlockers] = createSignal<EnvironmentDeleteBlockers | null>(null);
  const run = async () => {
    const refused = await deleteOrgEnvironment(props.org, props.name, blockers() !== null);
    if (refused !== null) {
      setBlockers(refused);
      // Keeps the dialog open: the button now names what it deletes too.
      throw new Error(
        "Overlays, grants, secrets or cloud identities are still held here. Delete them with the environment, or remove them first.",
      );
    }
    nav(environmentsHref(props.org));
  };
  return (
    <ConfirmDestructive
      title={`Delete ${props.name}?`}
      purpose={`Pipelines naming ${props.name} are refused until an environment of that name exists again.`}
      name={props.name}
      confirmLabel={blockers() ? cascadeDeleteLabel(blockers()!) : "Delete environment"}
      busyLabel="Deleting…"
      onConfirm={run}
      onClose={props.onClose}
    >
      <Show when={blockers()}>
        {(held) => (
          <>
            <p>These go with it, and cannot be brought back:</p>
            <ul>
              <For each={blockerLines(held())}>{(line) => <li>{line}</li>}</For>
            </ul>
          </>
        )}
      </Show>
    </ConfirmDestructive>
  );
}

/** Copy the Environment under a new name, then show what was copied and the
 *  checklist of what was not. Asks for a step-up: it copies secrets and the
 *  projects that may use it. */
export function DuplicateDialog(props: { org: string; env: OrgEnvironment; onClose: () => void }) {
  const nav = useNavigate();
  const [taken] = createResource(
    () => props.org,
    (org) => listOrgEnvironments(org).then((es) => (es ?? []).map((e) => e.name)).catch(() => []),
  );
  const [name, setName] = createSignal("");
  const [displayName, setDisplayName] = createSignal("");
  const [result, setResult] = createSignal<DuplicateEnvironmentResult | null>(null);
  const built = () => toDuplicateBody(name(), displayName(), taken() ?? []);
  const defaultShown = () => `${shownName(props.env)} (copy)`;

  const duplicate = useAction(async (body: NonNullable<ReturnType<typeof built>["body"]>) => {
    setResult(await duplicateOrgEnvironment(props.org, props.env.name, body));
  });
  const saving = duplicate.busy;
  const error = duplicate.failure;
  const save = () => {
    const body = built().body;
    if (body) void duplicate.run(body);
  };

  return (
    <Show
      when={result()}
      fallback={
        <Modal
          eyebrow={`${props.org} · environments`}
          title={`Duplicate ${environmentLabel(props.env)}`}
          purpose="A new environment with this one's baseline, eligibility, project overlays, privilege grants and secrets. This one is not changed."
          busy={saving()}
          onClose={props.onClose}
          after={{
            label: "After duplicating",
            value: "Pipelines still deploy into the old name until their environment: is changed.",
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
                busyLabel="Duplicating…"
                disabled={!!built().error}
                onClick={save}
              >
                Duplicate
              </BusyButton>
            </>
          }
        >
          <Field
            id="dup-env-name"
            label="New name"
            required
            help="Exactly the name pipelines will use; case matters. It cannot be changed later."
            error={name() ? (built().error ?? null) : null}
          >
            <Input mono autofocus placeholder="prod-eu" value={name()} onValue={setName} />
          </Field>
          <Field
            id="dup-env-display-name"
            label="Display name"
            help={`Blank shows "${defaultShown()}".`}
            error={displayNameError(displayName())}
          >
            <Input placeholder={defaultShown()} value={displayName()} onValue={setDisplayName} />
          </Field>
        </Modal>
      }
    >
      {(r) => <DuplicateResult org={props.org} old={props.env.name} result={r()} onClose={props.onClose} open={(n) => nav(environmentHref(props.org, n))} />}
    </Show>
  );
}

/** What a duplicate copied, and the checklist of what it did not. */
function DuplicateResult(props: {
  org: string;
  old: string;
  result: DuplicateEnvironmentResult;
  onClose: () => void;
  open: (name: string) => void;
}) {
  const created = () => props.result.environment;
  return (
    <Modal
      size="wide"
      eyebrow={`${props.org} · environments`}
      title={`Created ${environmentLabel(created())}`}
      purpose={`A copy of ${props.old}. ${props.old} is not changed.`}
      onClose={props.onClose}
      footer={
        <>
          <button class="btn btn-ghost" type="button" onClick={props.onClose}>
            Close
          </button>
          <button class="btn btn-primary" type="button" onClick={() => props.open(created().name)}>
            Open {shownName(created())}
          </button>
        </>
      }
    >
      <div class="dup-result">
        <h3 class="dup-h">Copied</h3>
        <ul class="dup-list">
          <For each={copiedSummary(props.result)}>{(line) => <li>{line}</li>}</For>
        </ul>
        <h3 class="dup-h">Not copied: to do</h3>
        <ol class="dup-list dup-todo">
          <For each={duplicateChecklist(props.old, props.result)}>
            {(item) => (
              <li>
                <b>{item.title}.</b> {item.detail}
                <Show when={item.items.length > 0}>
                  <div class="dup-items mono">{item.items.join(", ")}</div>
                </Show>
              </li>
            )}
          </For>
        </ol>
      </div>
    </Modal>
  );
}
