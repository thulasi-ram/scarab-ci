// A repository's secrets, or the org's, as a key list. Each key is one row with
// a summary of where it is set; expanding it shows one line per scope: the
// Repository default (the repo scope every Environment falls back to), then
// each Environment. Without a repo it is the org's list (Org settings ›
// Secrets): the Org default, then the org's value for each Environment, each
// line saying which repositories set their own in front of it, and a value
// saved there naming them once more: their Runs do not get it. Inherited and
// unset Environments fold behind a "N more" line, so the list stays readable
// with many Environments.
//
// In Org settings the page title names the list and holds its buttons; in a
// repository's Settings the panel has its own heading.
//
// Picking an Environment makes every row's summary say what a Run in that
// Environment gets for the key, and where it comes from.
//
// Reading the list needs Administer on the repository, or on the org for the
// org's: anyone else reads who can, and gets no New secret.
//
// Where the org has its own value of a key for an Environment, only an org
// admin sets the repository's in its place, changes it or clears it.
//
// Values are write-only: nothing here can display one. A line shows only which
// scope a value lives at, and an opened key ends with what the marks mean:
//
//   ●  set here          a value at exactly this scope
//   ○  inherited         none here; resolves from the repo default or the org
//   –  unset             resolves to nothing
//   ⊘  unset on purpose  a marker for a gap that is meant to be there; advisory
import { createResource, createSignal, createUniqueId, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import {
  fetchOrgSecretMatrix,
  fetchSecretMatrix,
  isForbidden,
  listSecrets,
  putSecret,
  deleteSecret,
  setSecretCellSilenced,
  columnScope,
  REPO_DEFAULT_COLUMN,
  type SecretMatrix,
} from "../api/client";
import {
  GLYPH,
  envSummary,
  foldLabel,
  isOrgKey,
  isOrgs,
  keySummary,
  matrixFromNames,
  namesSetAt,
  orgKeysAt,
  ownText,
  scopeColumns,
  scopeLabel,
  scopeLines,
  sortedKeys,
  stateText,
  statusAt,
  type SecretKeyRow,
} from "../secret-keys";
import { differencesHref } from "../repository-differences";
import { me } from "../session";
import { administers } from "../settings-nav";
import BusyButton, { useBusy } from "./BusyButton";
import { RowAction } from "./DetailRows";
import Icon from "./Icon";
import Modal, { ModalMessage } from "./Modal";
import { Checkbox, Field } from "./Field";
import PageAction from "./PageAction";
import SearchSelect from "./SearchSelect";
import { NewSecretDialog } from "./ScopedSecrets";
import SecretInput from "./SecretInput";
import SecretMatchDialog from "./SecretMatchDialog";

type Cell = { key: string; column: string };

/** Writes in flight, each under a key (the button that started it): which
 *  are running, the last error, and a runner. A write stays running until
 *  `onDone` has settled, so its button stops once the list shows the change. */
function useWrite(onDone: () => unknown) {
  const writes = useBusy();
  const [error, setError] = createSignal<string | null>(null);
  const run = (key: string, op: () => Promise<void>) =>
    writes.run(key, async () => {
      setError(null);
      try {
        await op();
        await onDone();
      } catch (e) {
        setError(e instanceof Error ? e.message : "Could not apply the change.");
      }
    });
  return { busy: writes.any, running: writes.busy, error, run };
}

/** A cell's key for a write that acts on it. */
const cellKey = (cell: Cell) => `${cell.key}\u0000${cell.column}`;

/** Add or remove one name in a set held by a signal. */
const toggleIn = (set: ReadonlySet<string>, name: string) => {
  const next = new Set(set);
  if (!next.delete(name)) next.add(name);
  return next;
};

/** What each mark of a scope line means, in the order the legend lists them. */
const LEGEND = [
  ["set", "set here"],
  ["inherited", "inherited"],
  ["unset", "unset"],
  ["silenced", "unset on purpose"],
] as const;

export default function SecretKeyList(props: {
  org: string;
  /** The repository; none is the org's own list. */
  repo?: string;
  /** The picked Environment; `""` is all of them. */
  environment: string;
  onEnvironment: (environment: string) => void;
}) {
  // The matrix carries every key the repo can resolve. Without it (a failed
  // read), the list falls back to the repo scope's own names. The read never
  // throws: a resource in its error state throws wherever it is used.
  const isOrg = () => !props.repo;
  const [data, { refetch }] = createResource(
    () => ({ org: props.org, repo: props.repo }),
    async (k): Promise<{ matrix?: SecretMatrix; partial?: boolean; why?: "forbidden" | "failed" }> => {
      try {
        const matrix = k.repo
          ? await fetchSecretMatrix(k.org, k.repo)
          : await fetchOrgSecretMatrix(k.org);
        return { matrix };
      } catch (e) {
        if (isForbidden(e)) return { why: "forbidden" };
      }
      try {
        return { matrix: matrixFromNames(await listSecrets(k)), partial: true };
      } catch {
        return { why: "failed" };
      }
    },
  );
  // `latest` keeps the list on screen while a write refetches it.
  const matrix = () => data.latest?.matrix;
  const forbidden = () => data.latest?.why === "forbidden";
  const envs = () => matrix()?.environments ?? [];
  const picked = () => (envs().includes(props.environment) ? props.environment : "");
  const names = () => (matrix() ? sortedKeys(matrix()!).map((r) => r.key) : []);
  const rowOf = (name: string) => matrix()?.keys.find((r) => r.key === name);

  const [open, setOpen] = createSignal<ReadonlySet<string>>(new Set());
  const [unfolded, setUnfolded] = createSignal<ReadonlySet<string>>(new Set());
  const [editing, setEditing] = createSignal<Cell | null>(null);
  const [clearing, setClearing] = createSignal<Cell | null>(null);
  const [creating, setCreating] = createSignal(false);
  const [checking, setChecking] = createSignal(false);
  const [silenceFor, setSilenceFor] = createSignal<string | null>(null);
  const silence = useWrite(() => refetch());
  /** The last value saved for the org that repositories have their own of. */
  const [behind, setBehind] = createSignal<{ name: string; own: string[] } | null>(null);
  const saved = (name: string, own: string[]) => {
    setBehind(own.length > 0 ? { name, own } : null);
    void refetch();
  };

  const toggleSilenced = (cell: Cell, on: boolean) => {
    setSilenceFor(cell.key);
    const repo = props.repo;
    if (!repo) return;
    void silence.run(cellKey(cell), () =>
      setSecretCellSilenced(props.org, repo, cell.column, cell.key, on),
    );
  };

  // A match from "Check a leaked value": open its key, unfold its Environment
  // line, and bring the row into view.
  const openKey = (key: string, environment?: string) => {
    setOpen((s) => new Set(s).add(key));
    if (environment) setUnfolded((s) => new Set(s).add(key));
    queueMicrotask(() =>
      document
        .querySelector<HTMLElement>(`li.skey[data-key="${CSS.escape(key)}"] .skey-h`)
        ?.scrollIntoView({ block: "nearest" }),
    );
  };

  const where = (column: string) =>
    column === REPO_DEFAULT_COLUMN ? `the ${scopeLabel(column, isOrg())}` : column;

  const ScopeLine = (p: { row: SecretKeyRow; column: string }) => {
    const s = () => statusAt(p.row, p.column);
    const cell = () => ({ key: p.row.key, column: p.column });
    const at = () => `${p.row.key} in ${where(p.column)}`;
    const locked = () => !isOrg() && isOrgs(p.row, p.column) && !administers(me(), props.org);
    return (
      <li class="skey-line">
        <span class={`skey-g skey-g-${s()}`} aria-hidden="true">{GLYPH[s()]}</span>
        <span class="skey-scope" classList={{ mono: p.column !== REPO_DEFAULT_COLUMN }}>
          {scopeLabel(p.column, isOrg())}
        </span>
        <span class="skey-state">{stateText(p.row, p.column, isOrg())}</span>
        <span class="skey-acts">
          <Show
            when={!locked()}
            fallback={
              <span
                class="subtle"
                title={`${props.org} has its own value of ${p.row.key} for ${p.column}. Only an org admin sets, changes or clears this repository's in its place.`}
              >
                Org admins only
              </span>
            }
          >
            <RowAction aria-label={`${s() === "set" ? "Edit" : "Set"} ${at()}`} onClick={() => setEditing(cell())}>
              {s() === "set" ? "Edit" : "Set"}
            </RowAction>
          </Show>
          <Show when={s() === "set" && !locked()}>
            <RowAction aria-label={`Clear ${at()}`} onClick={() => setClearing(cell())}>
              Clear
            </RowAction>
          </Show>
          <Show when={s() === "unset" && !isOrg()}>
            <BusyButton
              class="row-act"
              type="button"
              title="Mark this gap as meant to be there. Advisory: it changes nothing a Run gets."
              aria-label={`Mark ${at()} as unset on purpose`}
              busy={silence.running(cellKey(cell()))}
              busyLabel="Marking…"
              onClick={() => toggleSilenced(cell(), true)}
            >
              Unset on purpose
            </BusyButton>
          </Show>
          <Show when={s() === "silenced" && !isOrg()}>
            <BusyButton
              class="row-act"
              type="button"
              aria-label={`Unmark ${at()} as unset on purpose`}
              busy={silence.running(cellKey(cell()))}
              busyLabel="Unmarking…"
              onClick={() => toggleSilenced(cell(), false)}
            >
              Unmark
            </BusyButton>
          </Show>
        </span>
      </li>
    );
  };

  const KeyItem = (p: { name: string }) => {
    const id = createUniqueId();
    const row = () => rowOf(p.name);
    const isOpen = () => open().has(p.name);
    const isUnfolded = () => unfolded().has(p.name);
    const lines = () => scopeLines(matrix()!, row()!, picked() || undefined);
    const visible = () =>
      isUnfolded() ? scopeColumns(matrix()!) : lines().shown;
    return (
      <Show when={row()}>
        {(r) => (
          <li class="skey" data-key={p.name}>
            <button
              class="skey-h"
              type="button"
              aria-expanded={isOpen()}
              aria-controls={id}
              onClick={() => setOpen((s) => toggleIn(s, p.name))}
            >
              <Icon icon={isOpen() ? "chevron-down" : "chevron-right"} size={14} />
              <code class="mono skey-name">{p.name}</code>
              <Show when={!isOrg() && isOrgKey(r())}>
                <span class="skey-tag">org</span>
              </Show>
              <span class="skey-sum">
                <Show when={picked()} fallback={keySummary(matrix()!, r(), isOrg())}>
                  <span class={`skey-g skey-g-${statusAt(r(), picked())}`} aria-hidden="true">
                    {GLYPH[statusAt(r(), picked())]}
                  </span>{" "}
                  <span class="mono">{picked()}</span>: {envSummary(r(), picked(), isOrg())}
                </Show>
              </span>
            </button>
            <Show when={isOpen()}>
              <ul class="skey-lines" id={id}>
                <For each={visible()}>{(c) => <ScopeLine row={r()} column={c} />}</For>
                <Show when={lines().folded.length > 0}>
                  <li class="skey-line skey-fold">
                    <span class="skey-state">
                      {isUnfolded() ? "" : "… "}
                      {foldLabel(r(), lines().folded)}
                    </span>
                    <span class="skey-acts">
                      <button
                        class="row-act"
                        type="button"
                        aria-expanded={isUnfolded()}
                        onClick={() => setUnfolded((s) => toggleIn(s, p.name))}
                      >
                        {isUnfolded() ? "Hide" : "Show"}
                      </button>
                    </span>
                  </li>
                </Show>
                <Show when={silence.error() && silenceFor() === p.name}>
                  <li class="error">{silence.error()}</li>
                </Show>
                <li class="skey-legend">
                  <For each={LEGEND}>
                    {([status, means]) => (
                      <Show when={status !== "silenced" || !isOrg()}>
                        <span>
                          <span class={`skey-g skey-g-${status}`} aria-hidden="true">
                            {GLYPH[status]}
                          </span>{" "}
                          {means}
                        </span>
                      </Show>
                    )}
                  </For>
                </li>
              </ul>
            </Show>
          </li>
        )}
      </Show>
    );
  };

  // Once the list has answered: until then nobody knows whether the caller
  // may add to it.
  const NewButton = () => (
    <Show when={data.latest && !forbidden()}>
      <button class="btn btn-primary btn-sm" type="button" onClick={() => setCreating(true)}>
        <Icon icon="plus" size={14} /> New secret
      </button>
    </Show>
  );

  return (
    <div class="panel">
      <Show
        when={!isOrg()}
        fallback={
          <PageAction>
            <Show when={data.latest && !forbidden()}>
              <button class="btn btn-ghost btn-sm" type="button" onClick={() => setChecking(true)}>
                <Icon icon="search" size={14} /> Check a leaked value
              </button>
            </Show>
            <NewButton />
          </PageAction>
        }
      >
        <div class="panel-h">
          <span>
            Secrets{" "}
            <Show when={names().length > 0}>
              <span class="tok-count">{names().length}</span>
            </Show>
          </span>
          <NewButton />
        </div>
      </Show>
      <Show when={envs().length > 0 && names().length > 0}>
        <div class="skey-bar">
          <SearchSelect
            icon="shield-check"
            clearable
            placeholder="all environments"
            searchPlaceholder="Search environments…"
            value={picked()}
            onChange={props.onEnvironment}
            options={envs().map((e) => ({ value: e, label: e }))}
          />
        </div>
      </Show>
      <Show when={behind()}>
        {(b) => (
          <p class="skey-partial" role="status">
            <code class="mono">{b().name}</code> is saved. {ownText(b().own)}, so{" "}
            {b().own.length === 1 ? "its" : "their"} Runs do not get this one. See{" "}
            <A href={differencesHref(props.org, "secret")}>Repository differences</A>.
          </p>
        )}
      </Show>
      <Show when={data.latest?.partial}>
        <p class="skey-partial">
          Only the {scopeLabel(REPO_DEFAULT_COLUMN, isOrg())}: the values per Environment could not
          be loaded.
        </p>
      </Show>
      <Show
        when={names().length > 0}
        fallback={
          <div class="secrets-body">
            <Show when={data.latest} fallback={<p class="empty">loading…</p>}>
              <Show when={forbidden()}>
                <p class="empty">
                  Only an admin of {isOrg() ? props.org : "this repository"} can see and change its
                  secrets.
                </p>
              </Show>
              <Show when={data.latest?.why === "failed"}>
                <p class="error">
                  Could not load {isOrg() ? "the org's" : "this repository's"} secrets.
                </p>
              </Show>
              <Show when={matrix()}>
                <p class="empty">
                  No {isOrg() ? "org " : ""}secrets yet. Add one with New secret. A value is
                  encrypted at rest and never displayed: you can overwrite it but not read it back.
                </p>
              </Show>
            </Show>
          </div>
        }
      >
        <ul class="skey-list">
          <For each={names()}>{(name) => <KeyItem name={name} />}</For>
        </ul>
      </Show>

      <Show when={creating()}>
        <NewSecretDialog
          scope={props.repo ? { org: props.org, repo: props.repo } : { org: props.org }}
          defaultLabel={scopeLabel(REPO_DEFAULT_COLUMN, isOrg())}
          existing={(env) => (matrix() ? namesSetAt(matrix()!, env) : [])}
          orgAdminsOnly={(env) =>
            isOrg() || administers(me(), props.org) || !matrix() ? [] : orgKeysAt(matrix()!, env)
          }
          environments={envs()}
          environment={picked()}
          onClose={() => setCreating(false)}
          onSaved={saved}
        />
      </Show>
      <Show when={checking() && isOrg()}>
        <SecretMatchDialog
          org={props.org}
          onClose={() => setChecking(false)}
          onOpenKey={openKey}
          hasKey={(key) => names().includes(key)}
        />
      </Show>
      <Show when={editing()}>
        {(cell) => (
          <CellEditor
            org={props.org}
            repo={props.repo}
            cell={cell()}
            row={rowOf(cell().key)}
            onClose={() => setEditing(null)}
            onSaved={saved}
          />
        )}
      </Show>
      <Show when={clearing()}>
        {(cell) => (
          <ClearDialog
            org={props.org}
            repo={props.repo}
            cell={cell()}
            onClose={() => setClearing(null)}
            onSaved={() => saved(cell().key, [])}
          />
        )}
      </Show>
    </div>
  );
}

/** What clearing a scope falls back to: stated, never implied. */
const fallbackOf = (column: string, repo: string | undefined) =>
  repo
    ? column === REPO_DEFAULT_COLUMN
      ? "the org value, if the org has one"
      : `the org value for ${column} if the org has one, else whatever the Repository default resolves to`
    : column === REPO_DEFAULT_COLUMN
      ? "nothing from the org; a repository's own value is not affected"
      : "the Org default, unless the repository sets its own";

const eyebrowOf = (org: string, repo: string | undefined) =>
  `${repo ? `${org}/${repo}` : org} · secrets`;

/**
 * Edit ONE scope of a key. Which actions it offers depends on the scope's
 * state: set or replace a value here, clear the value here (falling back to the
 * broader scope), or toggle the advisory "unset on purpose" marker, which only
 * applies to a scope that resolves to nothing.
 */
function CellEditor(props: {
  org: string;
  repo?: string;
  cell: Cell;
  row: SecretKeyRow | undefined;
  onClose: () => void;
  onSaved: (name: string, own: string[]) => void;
}) {
  const [value, setValue] = createSignal("");
  let own: string[] = [];
  const write = useWrite(() => {
    props.onSaved(props.cell.key, own);
    props.onClose();
  });
  const status = () => (props.row ? statusAt(props.row, props.cell.column) : "unset");
  const inheritedFrom = () => props.row?.inherited_from[props.cell.column];
  const scope = () => columnScope(props.org, props.repo, props.cell.column);

  const save = () =>
    write.run("save", async () => {
      own = await putSecret({ ...scope(), name: props.cell.key, value: value() });
    });
  const clear = () => write.run("clear", () => deleteSecret(scope(), props.cell.key));
  const toggleSilenced = () => {
    const repo = props.repo;
    if (!repo) return;
    return write.run("silence", () =>
      setSecretCellSilenced(
        props.org,
        repo,
        props.cell.column,
        props.cell.key,
        status() !== "silenced",
      ),
    );
  };

  return (
    <Modal
      eyebrow={eyebrowOf(props.org, props.repo)}
      title={
        <>
          <span class="mono">{props.cell.key}</span> ·{" "}
          {scopeLabel(props.cell.column, !props.repo)}
        </>
      }
      purpose={`Encrypted at rest, never displayed. Clearing here falls back to ${fallbackOf(props.cell.column, props.repo)}.`}
      busy={write.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={write.error()}>
            <ModalMessage>{write.error()}</ModalMessage>
          </Show>
          <Show when={status() === "set"}>
            <BusyButton
              class="btn btn-danger"
              type="button"
              busy={write.running("clear")}
              busyLabel="Clearing…"
              disabled={write.busy() && !write.running("clear")}
              onClick={() => void clear()}
            >
              Clear here
            </BusyButton>
            <span class="sp" />
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={write.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={write.running("save")}
            busyLabel={status() === "set" ? "Replacing…" : "Setting…"}
            disabled={(write.busy() && !write.running("save")) || !value()}
            onClick={() => void save()}
          >
            <Icon icon="key-round" size={14} /> {status() === "set" ? "Replace" : "Set here"}
          </BusyButton>
        </>
      }
    >
      <p class="dlg-text">
        <Show when={status() === "set"}>A value is set at this scope. Saving replaces it.</Show>
        <Show when={status() === "inherited"}>
          Inherited from{" "}
          {!props.repo
            ? "the Org default"
            : inheritedFrom() === "org_environment"
              ? `the org's value for ${props.cell.column}`
              : inheritedFrom() === "org"
                ? "the org"
                : "the Repository default"}{" "}
          today.
          Saving <b>overrides it here only</b>.
        </Show>
        <Show when={status() === "unset" || status() === "silenced"}>
          Nothing resolves here today. Saving sets it at this scope.
        </Show>
      </p>
      <Field label="Value">
        <SecretInput
          autofocus
          placeholder="value (write-only)"
          value={value()}
          onValue={setValue}
          disabled={write.busy()}
        />
      </Field>
      <Show when={props.repo && (status() === "unset" || status() === "silenced")}>
        <Checkbox
          tone="warn"
          checked={status() === "silenced"}
          disabled={write.busy()}
          onChecked={() => void toggleSilenced()}
          label="Unset on purpose"
          help="Marks the gap as meant to be there. Advisory: it changes nothing a Run gets."
        />
      </Show>
    </Modal>
  );
}

/** Confirm clearing one scope's value; says what the scope falls back to. */
function ClearDialog(props: {
  org: string;
  repo?: string;
  cell: Cell;
  onClose: () => void;
  onSaved: () => void;
}) {
  const write = useWrite(() => {
    props.onSaved();
    props.onClose();
  });
  const clear = () =>
    write.run("clear", () =>
      deleteSecret(columnScope(props.org, props.repo, props.cell.column), props.cell.key),
    );
  return (
    <Modal
      size="narrow"
      eyebrow={eyebrowOf(props.org, props.repo)}
      title={
        <>
          Clear <span class="mono">{props.cell.key}</span> ·{" "}
          {scopeLabel(props.cell.column, !props.repo)}
        </>
      }
      purpose={`The value here is deleted. Runs then get ${fallbackOf(props.cell.column, props.repo)}.`}
      busy={write.busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={write.error()}>
            <ModalMessage>{write.error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={write.busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-danger"
            type="button"
            busy={write.running("clear")}
            busyLabel="Clearing…"
            onClick={() => void clear()}
          >
            Clear here
          </BusyButton>
        </>
      }
    >
      <p class="dlg-text">
        Values are never displayed, so a cleared value cannot be read back. Setting it again needs
        the value.
      </p>
    </Modal>
  );
}
