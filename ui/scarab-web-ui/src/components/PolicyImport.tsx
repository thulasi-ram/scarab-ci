// Settings › Policies › Import YAML: a file of org Policies, pasted or
// chosen, one `kind: policy` document each, separated by `---` lines.
//
// Preview asks the server what importing would do with each document (new,
// unchanged, changed, or an error) and lists it with its name and mode.
// Each row lists the checker's findings, warnings included.
// Import then saves the documents one at a time, each from its own YAML so
// its comments are kept: a new Policy is added, a change to an audit-mode
// Policy is saved over it, an unchanged one is skipped, and one that cannot
// be saved is left out. What a change to an enforced Policy may do is read
// from the live Policy, not the document. An enforced library or plugin list
// changed into the same kind of list is saved by the import, and its row
// first lists the entries it adds and removes (for a plugin list, the
// plugins whose gates it lets run); saving it needs a passkey, unless a
// step-up window is open. Any other change to an enforced Policy (its CEL
// rules, or a list turned into rules or another kind of list) is not
// applied here: its row opens that Policy's editor with the document as an
// unsaved draft, where the passkey is asked for.
// Nothing is all or nothing: each row shows its own result, and Preview
// again plans the same text anew, so a row that failed can be imported
// again while what landed shows as unchanged. A chosen file is read only up
// to the server's 256 KiB cap.
import { For, Show, createSignal } from "solid-js";
import { useNavigate } from "@solidjs/router";
import { createPolicy, planPolicyImport, updatePolicy, type PolicyImportRow } from "../api/client";
import { policyEditHref } from "../policy-editor";
import { diagnosticWithPath, importAction, importStatusLabel, isListRow, isNothingChanged } from "../policy-yaml";
import Modal, { ModalMessage } from "./Modal";
import { Field, Input, Textarea } from "./Field";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import Pill from "./Pill";

type RowResult = { ok: boolean; text: string };

/** The largest file the server plans (its cap), checked before reading. */
const MAX_IMPORT_BYTES = 256 * 1024;

export default function PolicyImportDialog(props: { org: string; onClose: () => void; onImported: () => void }) {
  const nav = useNavigate();
  const [yaml, setYaml] = createSignal("");
  const [reason, setReason] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [plan, setPlan] = createSignal<PolicyImportRow[] | null>(null);
  const [results, setResults] = createSignal<Record<number, RowResult>>({});
  // A plan is applied once: its versions are stale after.
  const [applied, setApplied] = createSignal(false);

  const setText = (text: string) => {
    setYaml(text);
    setPlan(null);
    setResults({});
    setApplied(false);
    setError(null);
  };
  const choose = async (input: HTMLInputElement) => {
    const file = input.files?.[0];
    // Cleared now, so choosing the same file again reads it again.
    input.value = "";
    if (!file) return;
    if (file.size > MAX_IMPORT_BYTES) {
      setError(`${file.name} is over 256 KiB, the most an import reads.`);
      return;
    }
    try {
      setText(await file.text());
    } catch {
      setError(`Could not read ${file.name}.`);
    }
  };

  // Plans the text, again after an import: what landed shows as unchanged,
  // and a row that failed can be imported once more.
  const previewing = useAction(async () => {
    setError(null);
    setResults({});
    setApplied(false);
    try {
      setPlan((await planPolicyImport(props.org, yaml())).documents);
    } catch (e) {
      // An older plan's versions may be stale: it is not offered again.
      setPlan(null);
      setError(e instanceof Error ? e.message : "The server refused it.");
    }
  });

  const toApply = () => (plan() ?? []).filter((r) => {
    const k = importAction(r).kind;
    return k === "create" || k === "update";
  });

  const importing = useAction(async () => {
    setError(null);
    for (const row of toApply()) {
      const action = importAction(row);
      try {
        if (action.kind === "create") {
          await createPolicy({ org: props.org }, { yaml: row.yaml }, reason());
          setResults((r) => ({ ...r, [row.index]: { ok: true, text: "added" } }));
        } else if (action.kind === "update") {
          const saved = await updatePolicy({ org: props.org }, action.id, { yaml: row.yaml }, action.version, reason());
          setResults((r) => ({ ...r, [row.index]: { ok: true, text: `saved as version ${saved.version}` } }));
        }
      } catch (e) {
        const text = e instanceof Error ? e.message : "The server refused it.";
        const result = isNothingChanged(text) ? { ok: true, text: "unchanged" } : { ok: false, text };
        setResults((r) => ({ ...r, [row.index]: result }));
      }
    }
    setApplied(true);
    props.onImported();
  });
  // Preview and Import read and write the same plan: one runs at a time.
  const busy = () => previewing.busy() || importing.busy();

  // The document in the editor, unsaved: a new one on `…/new`, a change to
  // an enforced one on that Policy's page.
  const open = (row: PolicyImportRow, id?: string) =>
    nav(policyEditHref(props.org, id), { state: { draft: row.policy, yaml: row.yaml } });

  return (
    <Modal
      size="wide"
      eyebrow={`${props.org} · policies`}
      title="Import YAML"
      purpose="Policies from a file, one kind: policy document each, separated by --- lines. Preview shows what each would do before anything is saved."
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            {applied() ? "Close" : "Cancel"}
          </button>
          <Show
            when={plan() && !applied()}
            fallback={
              <BusyButton
                class="btn btn-primary"
                type="button"
                busy={previewing.busy()}
                busyLabel="Previewing…"
                disabled={importing.busy() || yaml().trim() === ""}
                onClick={() => void previewing.run()}
              >
                {applied() ? "Preview again" : "Preview"}
              </BusyButton>
            }
          >
            <BusyButton
              class="btn btn-primary"
              type="button"
              busy={importing.busy()}
              busyLabel="Importing…"
              disabled={previewing.busy() || toApply().length === 0}
              onClick={() => void importing.run()}
            >
              {`Import ${toApply().length} ${toApply().length === 1 ? "policy" : "policies"}`}
            </BusyButton>
          </Show>
        </>
      }
    >
      <Field label="Policy YAML" help="Paste the file, or choose one.">
        <Textarea
          mono
          rows={10}
          autofocus
          value={yaml()}
          onValue={setText}
          disabled={busy()}
          placeholder={"kind: policy\nname: no-fork-deploys\ncheckpoint: run.create\nmode: audit\nrules:\n  - when: trigger.fork && pipeline.deploy\n    effect: deny\n    message: A fork may not deploy.\n---\nkind: policy\nname: …"}
        />
      </Field>
      <div>
        <label class="btn btn-ghost btn-sm">
          Choose a file
          <input
            type="file"
            accept=".yaml,.yml"
            hidden
            disabled={busy()}
            onChange={(e) => void choose(e.currentTarget)}
          />
        </label>
      </div>
      <Show when={plan()}>
        {(rows) => (
          <>
            <ul class="tok-list" aria-label="Documents in the file">
              <For each={rows()}>
                {(row) => {
                  const action = importAction(row);
                  const result = () => results()[row.index];
                  // A new library or plugin list has a form of its own,
                  // which the policy editor does not open.
                  const canOpen = action.kind === "open" || (action.kind === "create" && !isListRow(row));
                  const change = action.kind === "update" && action.enforced ? action.change : null;
                  const status = importStatusLabel(action);
                  return (
                    <li class="tok">
                      <div class="tok-head">
                        <span class="tok-name mono">{row.name ?? `document ${row.index + 1}`}</span>
                        <Show when={row.mode === "enforce"}>
                          <Pill tone="danger" title="Enforced: what it matches and a rule holds for is refused">
                            enforce
                          </Pill>
                        </Show>
                        <Show when={row.mode === "audit"}>
                          <Pill tone="copper" title="Its denies are recorded, not enforced">
                            audit
                          </Pill>
                        </Show>
                        <span class="subtle">
                          line {row.line} · {status}
                        </span>
                        <Show when={result()}>
                          {(r) => <span class={r().ok ? "" : "error"}>{r().text}</span>}
                        </Show>
                        <Show when={canOpen && row.policy}>
                          <span class="oenv-actions">
                            <button
                              class="btn btn-ghost btn-sm"
                              type="button"
                              disabled={busy()}
                              onClick={() => open(row, action.kind === "open" ? action.id : undefined)}
                            >
                              Open in editor
                            </button>
                          </span>
                        </Show>
                      </div>
                      <Show when={change}>
                        {(c) => (
                          <ul class="pol-diags" aria-label={`What importing ${row.name ?? ""} changes`}>
                            <For each={c().added}>
                              {(e) => (
                                <li class="pol-diag-warn">
                                  <Icon icon="plus" size={12} />
                                  <span>
                                    adds <span class="mono">{e}</span>
                                  </span>
                                </li>
                              )}
                            </For>
                            <For each={c().removed}>
                              {(e) => (
                                <li>
                                  <Icon icon="minus" size={12} />
                                  <span>
                                    removes <span class="mono">{e}</span>
                                  </span>
                                </li>
                              )}
                            </For>
                            <Show when={c().added.length === 0 && c().removed.length === 0}>
                              <li>
                                <span>same entries; other fields change</span>
                              </li>
                            </Show>
                          </ul>
                        )}
                      </Show>
                      <Show when={row.diagnostics.length > 0}>
                        <ul class="pol-diags" aria-label={`Problems with ${row.name ?? `document ${row.index + 1}`}`}>
                          <For each={row.diagnostics}>
                            {(d) => (
                              <li class={d.severity === "error" ? "pol-diag-error" : "pol-diag-warn"}>
                                <Icon icon={d.severity === "error" ? "alert-triangle" : "circle-dot"} size={12} />
                                <span>{diagnosticWithPath(d)}</span>
                              </li>
                            )}
                          </For>
                        </ul>
                      </Show>
                    </li>
                  );
                }}
              </For>
            </ul>
            <Field label="Reason" help="Recorded with each policy this import saves.">
              <Input value={reason()} onValue={setReason} disabled={busy() || applied()} />
            </Field>
          </>
        )}
      </Show>
    </Modal>
  );
}
