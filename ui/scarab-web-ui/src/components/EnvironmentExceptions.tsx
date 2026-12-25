// The projects that differ from an Environment's rules: what each one's own
// overlay adds, and the privileges an org admin gave it here (image digests, a
// raw k8s_overlay). Privileges go to one project at a time, never to the
// Environment as a whole. Grant privileges, or a project's Edit grant, opens a
// dialog that saves that one project's grant; Withdraw asks for its name.
import { For, Match, Show, Switch, createResource, createSignal } from "solid-js";
import {
  deletePrivilegeGrant,
  listEnvironmentProjects,
  putPrivilegeGrant,
  type EnvironmentProject,
} from "../api/client";
import { listedGrantTag, sameProjectName, toGrantBody, type ImageGrantRow } from "../environment-overlays";
import { overlayAdds } from "../environment-rules";
import BusyButton, { useAction, useBusy } from "./BusyButton";
import ConfirmDestructive from "./ConfirmDestructive";
import { DetailRow, DetailRows, RowAction } from "./DetailRows";
import { Segments } from "./EnvironmentRules";
import { Checkbox, Field, Input } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import Pill from "./Pill";

/** How many projects show before "Show all". */
const SHOWN = 5;

export default function EnvironmentExceptions(props: {
  org: string;
  env: string;
  /** The Helm chart owns the grants with the Environment: none is changed here. */
  readOnly: boolean;
}) {
  const [projects, { refetch }] = createResource(
    () => ({ org: props.org, env: props.env }),
    (k) => listEnvironmentProjects(k.org, k.env),
  );
  const rows = () => (projects.error ? [] : (projects.latest ?? []));
  const [all, setAll] = createSignal(false);
  const shown = () => (all() ? rows() : rows().slice(0, SHOWN));
  const [withdrawing, setWithdrawing] = createSignal<string | null>(null);

  // The dialog's starting point: a new grant (no project yet), or the grant
  // a project holds now, read when its edit grant was clicked.
  const [editing, setEditing] = createSignal<GrantDraft | null>(null);
  const [loadError, setLoadError] = createSignal<string | null>(null);

  /** Open the dialog, clearing an earlier load failure. */
  const open = (draft: GrantDraft) => {
    setLoadError(null);
    setEditing(draft);
  };
  /** Read a project's current grant, then open the dialog on it. A read that
   *  returns after a later one started, or after a dialog opened meanwhile,
   *  is dropped, so it never replaces a dialog someone is typing in. */
  const loading = useBusy();
  let latest = 0;
  const edit = (name: string) => {
    const ticket = ++latest;
    void loading.run(name, async () => {
      setLoadError(null);
      try {
        const listed = (await listEnvironmentProjects(props.org, props.env)).find((p) =>
          sameProjectName(p.project, name),
        );
        if (ticket !== latest || editing()) return;
        const grant = listed?.privilege_grant;
        open({
          project: name,
          tag: listedGrantTag(listed),
          permitOverlay: grant?.permit_k8s_overlay ?? false,
          rows:
            grant && grant.privileged_images.length > 0
              ? grant.privileged_images.map((g) => ({
                  digest: g.image_digest,
                  privileged: g.privileged ?? false,
                  capabilities: (g.capabilities ?? []).join(", "),
                }))
              : [blankGrantRow()],
        });
      } catch (e) {
        if (ticket !== latest || editing()) return;
        setLoadError(e instanceof Error ? e.message : `Could not load ${name}'s grant.`);
      }
    });
  };

  return (
    <div class="panel">
      <div class="panel-h">
        <span>Project exceptions</span>
        <Show when={!props.readOnly} fallback={<span class="subtle">Set by Helm</span>}>
          <button
            class="btn btn-ghost btn-sm"
            onClick={() => {
              // A read still in flight for a row is now stale.
              latest++;
              open({ project: null, tag: null, permitOverlay: false, rows: [blankGrantRow()] });
            }}
          >
            <Icon icon="plus" size={14} /> Grant privileges
          </button>
        </Show>
      </div>
      <Show when={loadError()}>
        <p class="error panel-note">{loadError()}</p>
      </Show>
      <Switch
        fallback={
          <DetailRows>
            <For each={shown()}>
              {(p) => (
                <ProjectRow
                  row={p}
                  readOnly={props.readOnly}
                  opening={loading.busy(p.project)}
                  onEdit={() => edit(p.project)}
                  onWithdraw={() => setWithdrawing(p.project)}
                />
              )}
            </For>
            <Show when={rows().length > shown().length}>
              <div class="drow-more">
                <RowAction onClick={() => setAll(true)}>Show all {rows().length} projects</RowAction>
              </div>
            </Show>
          </DetailRows>
        }
      >
        <Match when={projects.error}>
          <p class="error panel-note">Could not load the projects.</p>
        </Match>
        <Match when={projects.latest === undefined}>
          <p class="empty panel-note">loading…</p>
        </Match>
        <Match when={rows().length === 0}>
          <p class="empty panel-note">None. A project adds rules on its own Environments tab.</p>
        </Match>
      </Switch>
      <Show when={editing()} keyed>
        {(draft) => (
          <GrantDialog
            org={props.org}
            env={props.env}
            draft={draft}
            onClose={() => setEditing(null)}
            onSaved={() => {
              setEditing(null);
              void refetch();
            }}
          />
        )}
      </Show>
      <Show when={withdrawing()} keyed>
        {(project) => (
          <ConfirmDestructive
            title={`Withdraw ${project}'s privilege grant on ${props.env}?`}
            purpose={`${project}'s steps here can no longer use the privileges it gave.`}
            name={project}
            confirmLabel="Withdraw grant"
            busyLabel="Withdrawing grant…"
            onConfirm={async () => {
              await deletePrivilegeGrant(props.org, props.env, project);
              void refetch();
            }}
            onClose={() => setWithdrawing(null)}
          />
        )}
      </Show>
    </div>
  );
}

/** One project: what its overlay adds to the rules, and its privileges. */
function ProjectRow(props: {
  row: EnvironmentProject;
  readOnly: boolean;
  /** Its grant is being read for the dialog. */
  opening: boolean;
  onEdit: () => void;
  onWithdraw: () => void;
}) {
  const grant = () => props.row.privilege_grant;
  return (
    <DetailRow
      label={<span class="mono">{props.row.project}</span>}
      locked={props.readOnly}
      note={
        <Show when={grant()}>
          {(g) => (
            <span title={g().privileged_images.map((i) => i.image_digest).join("\n")}>
              Privileges: {grantText(g())}
            </span>
          )}
        </Show>
      }
      action={
        props.readOnly ? undefined : (
          <>
            <BusyButton class="row-act" busy={props.opening} busyLabel="Reading…" onClick={props.onEdit}>
              {grant() ? "Edit grant" : "Grant"}
            </BusyButton>
            <Show when={grant()}>
              <RowAction aria-label={`Withdraw the grant of ${props.row.project}`} onClick={props.onWithdraw}>
                Withdraw
              </RowAction>
            </Show>
          </>
        )
      }
    >
      <Segments of={props.row.overlay ? overlayAdds(props.row.overlay) : [{ text: "No rules of its own" }]} />{" "}
      <Show when={!props.row.eligible}>
        <Pill tone="copper">not eligible</Pill>
      </Show>
    </DetailRow>
  );
}

/** A grant in a few words. */
function grantText(g: NonNullable<EnvironmentProject["privilege_grant"]>): string {
  const n = g.privileged_images.length;
  const parts = n > 0 ? [`${n} image${n === 1 ? "" : "s"}`] : [];
  if (g.permit_k8s_overlay) parts.push("raw k8s_overlay");
  return parts.join(", ") || "none";
}

/** What the grant dialog opens with. `project` is null for a new grant, whose
 *  project is typed in the dialog; `tag` is the stored grant's tag, or null
 *  when the project holds none. */
type GrantDraft = {
  project: string | null;
  tag: string | null | undefined;
  permitOverlay: boolean;
  rows: ImageGrantRow[];
};

const blankGrantRow = (): ImageGrantRow => ({ digest: "", privileged: false, capabilities: "" });

/** One project's privilege grant, in a dialog. Saving replaces the project's
 *  whole grant. A grant opened from a project's row replaces only the grant it
 *  was read with (its tag); a new grant creates only, so it never replaces a
 *  grant its author did not see. */
function GrantDialog(props: {
  org: string;
  env: string;
  draft: GrantDraft;
  onClose: () => void;
  onSaved: () => void;
}) {
  const fixed = props.draft.project;
  const [project, setProject] = createSignal(fixed ?? "");
  const [rows, setRows] = createSignal<ImageGrantRow[]>(props.draft.rows);
  const [permitOverlay, setPermitOverlay] = createSignal(props.draft.permitOverlay);
  const [error, setError] = createSignal<string | null>(null);
  const built = () => toGrantBody(rows(), permitOverlay());
  const problem = () => (project().trim() ? (built().error ?? null) : "Name a project.");
  const setRow = (i: number, patch: Partial<ImageGrantRow>) =>
    setRows((rs) => rs.map((r, j) => (j === i ? { ...r, ...patch } : r)));

  const saveAction = useAction(async (body: NonNullable<ReturnType<typeof built>["body"]>) => {
    setError(null);
    try {
      await putPrivilegeGrant(props.org, props.env, project().trim(), body, fixed !== null ? props.draft.tag : null);
      props.onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Could not save the grant.");
    }
  });
  const saving = saveAction.busy;
  const save = () => {
    const body = built().body;
    if (body && !problem()) void saveAction.run(body);
  };

  return (
    <Modal
      eyebrow={`${props.org} · ${props.env}`}
      title={fixed !== null ? `Privileges for ${fixed}` : "Grant privileges"}
      purpose="Image digests and a raw k8s_overlay this project's steps may use here. Saving replaces the project's whole grant."
      busy={saving()}
      onClose={props.onClose}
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
            busyLabel="Saving grant…"
            disabled={!!problem()}
            onClick={save}
          >
            Save grant
          </BusyButton>
        </>
      }
    >
      <Field id="env-grant-project" label="Project">
        <Input
          mono
          autofocus={fixed === null}
          readOnly={fixed !== null}
          placeholder="project (repository) name"
          value={project()}
          onValue={setProject}
        />
      </Field>
      <div class="f">
        <div class="f-l">
          <span class="f-lbl">Image digests</span>
        </div>
        <div class="oenv-rows">
          <For each={rows()}>
            {(row, i) => (
              <div class="oenv-row env-grant-row">
                <Input
                  mono
                  aria-label="image digest"
                  placeholder="sha256:…"
                  value={row.digest}
                  onValue={(v) => setRow(i(), { digest: v })}
                />
                <Input
                  mono
                  aria-label="capabilities"
                  placeholder="capabilities (NET_ADMIN, …)"
                  value={row.capabilities}
                  onValue={(v) => setRow(i(), { capabilities: v })}
                />
                <span title="May run as a privileged container">
                  <Checkbox
                    checked={row.privileged}
                    onChecked={(v) => setRow(i(), { privileged: v })}
                    label="privileged"
                  />
                </span>
                <button
                  class="btn btn-ghost btn-sm"
                  type="button"
                  title="Remove this image"
                  aria-label="Remove this image"
                  onClick={() => setRows((rs) => rs.filter((_, j) => j !== i()))}
                >
                  <Icon icon="x" size={12} />
                </button>
              </div>
            )}
          </For>
          <div>
            <button class="btn btn-ghost btn-sm" type="button" onClick={() => setRows((rs) => [...rs, blankGrantRow()])}>
              <Icon icon="plus" size={12} /> add image
            </button>
          </div>
        </div>
        <p class="f-help">
          A step may use a granted privilege only with an image pinned to one of these digests (
          <span class="mono">repo@sha256:…</span>).
        </p>
      </div>
      <Checkbox
        checked={permitOverlay()}
        onChecked={setPermitOverlay}
        label="This project's steps here may set a raw k8s_overlay"
      />
      <Show when={problem() && project().trim()}>
        <p class="error">{problem()}</p>
      </Show>
    </Modal>
  );
}
