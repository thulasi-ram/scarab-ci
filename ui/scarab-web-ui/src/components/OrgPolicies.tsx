// Settings › Policies: the org's CEL policies.
//
// One table row per Policy: its name with its version, whether it is in audit
// mode or owned by the Helm chart, its checkpoint, what it applies to, and how
// many Runs or Steps it denied (or, in audit mode, would have denied) in the
// last 7 days. An audit-mode Policy can be enforced from its row; Manage opens
// its page, with its editor, its history and its decisions. Beside the page
// title, New policy opens the editor on its own page, and More has Export
// YAML, which downloads every org Policy as one file, and Import YAML, which
// reads such a file back (see PolicyImport.tsx).
//
// Rules with a form of their own are edited next to what they govern, not
// here: library and plugin policies on Libraries and Plugins, an
// Environment's rules on its page, a token's scope when it is minted.
import { For, Show, createResource, createSignal } from "solid-js";
import { A } from "@solidjs/router";
import { listOrgPolicies, policyDecisionCounts, updatePolicy, type PolicyRecord } from "../api/client";
import {
  appliesToEnvironments,
  appliesToProjects,
  isCelPolicy,
  type PolicyBody,
  type StoredPolicyLike,
} from "../policies";
import { policyEditHref, windowCountLabel, type WindowCounts } from "../policy-editor";
import { exportYaml, hasYamlComments, withMode } from "../policy-yaml";
import { absTime, relTime } from "../fmt";
import BusyButton, { useAction } from "./BusyButton";
import Icon from "./Icon";
import { ManagedPill } from "./ManagedByChart";
import Modal, { ModalMessage } from "./Modal";
import PageAction from "./PageAction";
import Pill from "./Pill";
import PolicyImportDialog from "./PolicyImport";
import RowMenu from "./RowMenu";

/** The window the list's counts cover. */
const WINDOW_DAYS = 7;

// The schema leaves a Policy's body opaque; this reads it as the shape
// `policies.ts` names.
const asStored = (ps: readonly PolicyRecord[]): StoredPolicyLike[] =>
  ps.map((p) => ({ ...p, policy: p.policy as unknown as PolicyBody }));

export default function OrgPolicies(props: { org: string }) {
  const [epoch, setEpoch] = createSignal(0);
  const [policies] = createResource(
    () => ({ org: props.org, epoch: epoch() }),
    (k) => listOrgPolicies(k.org),
  );
  const [counts] = createResource(
    () => ({ org: props.org, epoch: epoch() }),
    (k) => policyDecisionCounts(k.org, Date.now() - WINDOW_DAYS * 86_400_000).catch(() => null),
  );
  const [enforcing, setEnforcing] = createSignal<StoredPolicyLike | null>(null);
  const [importing, setImporting] = createSignal(false);
  const [notice, setNotice] = createSignal<string | null>(null);

  const stored = () => asStored(policies() ?? []);
  const cel = () => stored().filter(isCelPolicy).sort((a, b) => a.name.localeCompare(b.name));
  const countOf = (id: string): WindowCounts | undefined => counts()?.policies.find((c) => c.policy_id === id);
  // Every live org Policy, CEL and typed settings alike, as one file.
  const download = () => {
    const live = stored().filter((p) => !p.deleted && p.level === "org");
    const url = URL.createObjectURL(new Blob([exportYaml(live)], { type: "text/yaml" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = "policies.yaml";
    a.click();
    setTimeout(() => URL.revokeObjectURL(url), 0);
  };
  // `null` is the server answering "no policy store here".
  const available = () => !policies.error && policies.latest !== null && policies.latest !== undefined;

  return (
    <>
      <Show when={notice()}>
        <p class="notice-ok">{notice()}</p>
      </Show>
      <Show when={available()}>
        <PageAction>
          <A class="btn btn-primary btn-sm" href={policyEditHref(props.org)}>
            <Icon icon="plus" size={14} /> New policy
          </A>
          <RowMenu
            text="More"
            label="More policy actions"
            items={[
              {
                label: "Export YAML",
                icon: "download",
                note: "Every org policy in one file, policies.yaml",
                off: stored().length === 0 ? "No policies to export" : undefined,
                run: download,
              },
              {
                label: "Import YAML",
                icon: "upload",
                note: "Shows what each would do before it saves",
                run: () => setImporting(true),
              },
            ]}
          />
        </PageAction>
      </Show>
      <div class="panel">
        <div class="secrets-body">
          <Show when={!policies.error} fallback={<p class="error">Could not load the org's policies.</p>}>
            <Show when={!policies.loading || policies.latest} fallback={<p class="empty">loading…</p>}>
              <Show
                when={policies.latest !== null}
                fallback={<p class="empty">Policies are not configured on this server.</p>}
              >
                <Show
                  when={cel().length > 0}
                  fallback={
                    <p class="empty">
                      No CEL policies in {props.org}. A policy is a rule over what a Run, a Step launch
                      or a gate approval carries, such as "no deploys from a fork".
                    </p>
                  }
                >
                  <div class="table-scroll">
                    <table class="table lib-table pol-table fold" aria-label="CEL policies">
                      <thead>
                        <tr>
                          <th>Policy</th>
                          <th>Checkpoint</th>
                          <th>Applies to</th>
                          <th class="nowrap">Denied in {WINDOW_DAYS} days</th>
                          <th class="acts" />
                        </tr>
                      </thead>
                      <tbody>
                        <For each={cel()}>
                          {(p) => (
                            <tr>
                              <td class="keep">
                                <A class="mono pol-name oenv-link" href={policyEditHref(props.org, p.id)}>
                                  {p.name}
                                </A>
                                <span class="pol-tags">
                                  <Show when={p.policy.mode === "audit"}>
                                    <Pill tone="copper" title="Its denies are recorded, not enforced">
                                      audit
                                    </Pill>
                                  </Show>
                                  <Show when={p.managed_by_chart}>{(m) => <ManagedPill managed={m()} />}</Show>
                                  <span class="subtle" title={absTime(p.updated_at)}>
                                    version {p.version} · changed {relTime(p.updated_at)}
                                  </span>
                                </span>
                              </td>
                              <td data-th="Checkpoint:">
                                <span class="mono">{p.policy.checkpoint}</span>
                              </td>
                              <td data-th="Applies to:">
                                <span class="mono">{appliesToProjects(p.policy)}</span>
                                <span class="pol-envs">
                                  environments: <span class="mono">{appliesToEnvironments(p.policy)}</span>
                                </span>
                              </td>
                              <td class="nowrap" data-th={`Denied in ${WINDOW_DAYS} days:`}>
                                <Show when={counts()} fallback="no counts">
                                  {windowCountLabel(countOf(p.id), p.policy.mode)}
                                </Show>
                              </td>
                              <td class="acts keep">
                                <Show when={p.policy.mode === "audit" && !p.managed_by_chart}>
                                  <button class="btn btn-ghost btn-sm" type="button" onClick={() => setEnforcing(p)}>
                                    Enforce
                                  </button>
                                </Show>
                                <A class="btn btn-ghost btn-sm" href={policyEditHref(props.org, p.id)}>
                                  {p.managed_by_chart ? "Open" : "Manage"}
                                </A>
                              </td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </div>
                </Show>
              </Show>
            </Show>
          </Show>
        </div>
      </div>

      <Show when={enforcing()}>
        {(p) => (
          <EnforceDialog
            org={props.org}
            policy={p()}
            counts={countOf(p().id)}
            onClose={() => setEnforcing(null)}
            onSaved={() => setEpoch((n) => n + 1)}
            onDone={() => {
              // Read before the dialog closes: the accessor is gone after.
              const name = p().name;
              setEnforcing(null);
              setNotice(`${name} is enforced.`);
              setEpoch((n) => n + 1);
            }}
          />
        )}
      </Show>
      <Show when={importing()}>
        <PolicyImportDialog
          org={props.org}
          onClose={() => setImporting(false)}
          onImported={() => setEpoch((n) => n + 1)}
        />
      </Show>
    </>
  );
}

/** Enforce an audit-mode Policy. Moving to enforce tightens, so it needs no
 *  passkey. A Policy saved from YAML is saved from its YAML with the mode
 *  line changed, so its comments stay. The server parses that text: when
 *  the saved Policy is not enforced, the dialog says so and stays open. */
function EnforceDialog(props: {
  org: string;
  policy: StoredPolicyLike;
  counts: WindowCounts | undefined;
  onClose: () => void;
  /** A version was saved, enforced or not: the list reads it again. */
  onSaved: () => void;
  onDone: () => void;
}) {
  const [error, setError] = createSignal<string | null>(null);
  // A version was saved that is not enforced: this dialog's version is
  // stale, so it cannot save again.
  const [stale, setStale] = createSignal(false);
  const yaml = () => (props.policy.yaml ? withMode(props.policy.yaml, "enforce") : null);
  // YAML whose mode line cannot be found is saved as JSON, which drops it.
  const dropsComments = () => yaml() === null && hasYamlComments(props.policy.yaml);
  const enforce = useAction(async () => {
    setError(null);
    const text = yaml();
    try {
      const saved = await updatePolicy(
        { org: props.org },
        props.policy.id,
        text !== null ? { yaml: text } : { policy: { ...props.policy.policy, mode: "enforce" } },
        props.policy.version,
        "enforce",
      );
      if ((saved.policy as unknown as { mode?: string }).mode !== "enforce") {
        props.onSaved();
        setStale(true);
        setError(
          `Saved as version ${saved.version}, but its YAML still reads as audit mode. Set its mode in the policy's YAML view.`,
        );
        return;
      }
      props.onDone();
    } catch (e) {
      setError(e instanceof Error ? e.message : "The server refused it.");
    }
  });
  const busy = enforce.busy;
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · policies`}
      title={`Enforce ${props.policy.name}?`}
      purpose="From now on, what it matches and a rule holds for is refused."
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={error()}>
            <ModalMessage>{error()}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={props.onClose} disabled={busy()}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={busy()}
            busyLabel="Enforcing…"
            disabled={stale()}
            onClick={() => void enforce.run()}
          >
            Enforce
          </BusyButton>
        </>
      }
    >
      <p>
        In the last {WINDOW_DAYS} days it would have denied {props.counts?.would_deny ?? 0} time
        {(props.counts?.would_deny ?? 0) === 1 ? "" : "s"}. Moving it back to audit later asks for a
        passkey.
      </p>
      <Show when={dropsComments()}>
        <p class="subtle">Its YAML has no single mode line to change, so it is saved without its comments.</p>
      </Show>
    </Modal>
  );
}
