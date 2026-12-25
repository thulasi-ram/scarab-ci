// The GitHub Apps of an org's Connections: an App the organization created
// on GitHub and registered here. Its connections mint tokens with its key,
// and its webhook deliveries are verified with its own secret, not the
// server's.
//
// Registering asks GitHub what the App is (the key must be the App's), sets
// the App's webhook to this server's URL with a new secret, and adds the
// App's installations on the organization's account. When the App's webhook
// posts elsewhere, the server asks first, and the admin confirms the move.
//
// A row's action is Install, on GitHub; finding the App's installations,
// rotating its webhook secret, replacing its key and removing it are in the
// row's menu, and what they answered shows under the row.
//
// The private key is typed once and never shown again; nothing here can
// show it or the webhook secret.
import { createResource, createSignal, For, Show } from "solid-js";
import {
  deleteGithubApp,
  listGithubApps,
  registerGithubApp,
  replaceGithubAppKey,
  rotateGithubAppWebhookSecret,
  syncGithubApp,
  WebhookUrlDiffers,
  type AppInstallationResult,
  type OrgGithubApp,
} from "../api/client";
import { confirmationLine, githubAppChips, installationLines, needingConfirmation, privateKeyProblem } from "../github-apps";
import { absTime, relTime } from "../fmt";
import BusyButton, { useBusy } from "./BusyButton";
import Chips from "./Chips";
import ConfirmDestructive from "./ConfirmDestructive";
import { DetailItem, DetailRow, DetailRows } from "./DetailRows";
import { Field, Input, Textarea } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import RowMenu from "./RowMenu";

export default function GithubApps(props: { org: string; onChange?: () => void }) {
  const [epoch, setEpoch] = createSignal(0);
  const [apps] = createResource(
    () => ({ org: props.org, epoch: epoch() }),
    (k) => listGithubApps(k.org),
  );
  const reload = () => {
    setEpoch((e) => e + 1);
    props.onChange?.();
  };
  const [registering, setRegistering] = createSignal(false);
  const [replacing, setReplacing] = createSignal<OrgGithubApp | null>(null);
  const [removing, setRemoving] = createSignal<OrgGithubApp | null>(null);
  // What the last look for an App's installations answered, under its row.
  const [found, setFound] = createSignal<{ appId: number; notes: string[]; held: AppInstallationResult[] } | null>(null);
  const foundFor = (a: OrgGithubApp) => {
    const f = found();
    return f?.appId === a.app_id ? f : null;
  };
  const acts = useBusy();
  const rows = () => (apps.error ? [] : (apps()?.apps ?? []));

  const sync = (appId: number, confirm?: number) =>
    acts.run(confirm == null ? `sync-${appId}` : `confirm-${appId}-${confirm}`, async () => {
      const r = await syncGithubApp(props.org, appId, confirm);
      setFound({
        appId,
        held: needingConfirmation(r.installations),
        notes: r.installations_unavailable
          ? [`GitHub did not list the installations: ${r.installations_unavailable}`]
          : r.installations.length > 0
            ? installationLines(r.installations)
            : ["GitHub lists no installation of this App."],
      });
      reload();
    });
  const rotate = (a: OrgGithubApp) =>
    acts.run(`rotate-${a.app_id}`, async () => {
      try {
        await rotateGithubAppWebhookSecret(props.org, a.app_id);
      } finally {
        reload();
      }
    });
  /** The menu's request that runs on this App now. */
  const running = (a: OrgGithubApp) =>
    acts.busy(`sync-${a.app_id}`)
      ? "Looking for installations…"
      : acts.busy(`rotate-${a.app_id}`)
        ? "Rotating the webhook secret…"
        : null;

  return (
    <div class="panel">
      <div class="panel-h">
        <span>GitHub Apps</span>
        <button class="btn btn-ghost btn-sm" onClick={() => setRegistering(true)}>
          <Icon icon="plus" size={14} /> Register GitHub App
        </button>
      </div>
      <Show when={!apps.error} fallback={<p class="error panel-note">Could not load the GitHub Apps.</p>}>
        <Show
          when={rows().length > 0}
          fallback={
            <p class="empty panel-note">
              {apps.loading ? "loading…" : "No App of its own: the organization's connections use the server's App."}
            </p>
          }
        >
          <DetailRows list="GitHub Apps">
            <For each={rows()}>
              {(a) => (
                <DetailItem>
                  <DetailRow
                    label={
                      <a class="oenv-link" href={a.html_url} target="_blank" rel="noreferrer">
                        {a.name || a.slug}
                      </a>
                    }
                    note={
                      <>
                        <span class="mono">{a.app_id}</span> ·{" "}
                        <span title={absTime(a.registered_at)}>registered {relTime(a.registered_at)}</span> by{" "}
                        <span class="mono">{a.registered_by}</span>
                      </>
                    }
                    action={
                      <>
                        <Show
                          when={running(a)}
                          fallback={
                            <a class="row-act" href={a.install_url} target="_blank" rel="noreferrer">
                              Install
                            </a>
                          }
                        >
                          {(label) => (
                            <span class="drow-busy" role="status">
                              <span class="btn-spin" aria-hidden="true" /> {label()}
                            </span>
                          )}
                        </Show>
                        <RowMenu
                          label={`Actions for ${a.name || a.slug}`}
                          items={[
                            {
                              label: "Find installations",
                              icon: "search",
                              note: "Adds the ones on the organization's account",
                              off: running(a) ?? undefined,
                              run: () => void sync(a.app_id),
                            },
                            {
                              label: "Rotate webhook secret",
                              icon: "rotate-cw",
                              note: "The old one stops ten minutes after GitHub confirms",
                              off: running(a) ?? undefined,
                              run: () => void rotate(a),
                            },
                            { label: "Replace key", icon: "key-round", run: () => setReplacing(a) },
                            { label: "Remove", icon: "trash-2", danger: true, rule: true, run: () => setRemoving(a) },
                          ]}
                        />
                      </>
                    }
                  >
                    <Show when={a.connections.length > 0} fallback="No connections">
                      <span class="mono">{a.connections.join(", ")}</span>
                    </Show>{" "}
                    <Chips chips={githubAppChips(a)} />
                  </DetailRow>
                  <For each={[acts.failure(`sync-${a.app_id}`), acts.failure(`rotate-${a.app_id}`)]}>
                    {(f) => (
                      <Show when={f}>
                        <p class="error drow-msg">{f}</p>
                      </Show>
                    )}
                  </For>
                  <Show when={foundFor(a)}>
                    {(f) => (
                      <>
                        <For each={f().notes}>{(n) => <p class="subtle drow-msg">{n}</p>}</For>
                        <For each={f().held}>
                          {(h) => (
                            <div class="drow-msg gha-held">
                              <span>{confirmationLine(h)}</span>
                              <BusyButton
                                class="btn btn-ghost btn-sm"
                                busy={acts.busy(`confirm-${a.app_id}-${h.installation_id}`)}
                                busyLabel="Registering…"
                                onClick={() => void sync(a.app_id, h.installation_id)}
                              >
                                Register this installation
                              </BusyButton>
                              <Show when={acts.failure(`confirm-${a.app_id}-${h.installation_id}`)}>
                                {(why) => <p class="error">{why()}</p>}
                              </Show>
                            </div>
                          )}
                        </For>
                      </>
                    )}
                  </Show>
                </DetailItem>
              )}
            </For>
          </DetailRows>
        </Show>
      </Show>
      <Show when={registering()}>
        <RegisterGithubApp
          org={props.org}
          webhookUrl={apps()?.webhook_url ?? ""}
          onDone={(lines, appId, installations) => {
            // An installation known to be the org's only by its login waits
            // for the admin: the same confirm buttons as Find installations.
            setFound({ appId, notes: lines, held: needingConfirmation(installations) });
            setRegistering(false);
            reload();
          }}
          onCancel={() => setRegistering(false)}
        />
      </Show>
      <Show when={replacing()}>
        {(a) => (
          <ReplaceKey
            org={props.org}
            app={a()}
            onDone={() => {
              setReplacing(null);
              reload();
            }}
            onCancel={() => setReplacing(null)}
          />
        )}
      </Show>
      <Show when={removing()}>
        {(a) => (
          <ConfirmDestructive
            title={`Remove GitHub App ${a().name || a().slug}?`}
            purpose="Its key and webhook secrets are deleted from this server."
            name={String(a().app_id)}
            confirmLabel="Remove App"
            busyLabel="Removing App…"
            onConfirm={async () => {
              await deleteGithubApp(props.org, a().app_id);
              reload();
            }}
            onClose={() => setRemoving(null)}
          >
            <p>
              An App a connection mints with cannot be removed: remove those connections, or move
              them to another App, first. The App itself stays on GitHub.
            </p>
          </ConfirmDestructive>
        )}
      </Show>
    </div>
  );
}

function RegisterGithubApp(props: {
  org: string;
  webhookUrl: string;
  onDone: (lines: string[], appId: number, installations: AppInstallationResult[]) => void;
  onCancel: () => void;
}) {
  const [appId, setAppId] = createSignal("");
  const [key, setKey] = createSignal("");
  const [differs, setDiffers] = createSignal<WebhookUrlDiffers | null>(null);
  const work = useBusy();
  const id = () => (/^\d{1,18}$/.test(appId().trim()) ? Number(appId().trim()) : null);
  const keyProblem = () => privateKeyProblem(key());
  const ready = () => id() != null && key().trim() !== "" && keyProblem() == null;

  const register = (replace: boolean) =>
    work.run("", async () => {
      try {
        const r = await registerGithubApp(props.org, {
          appId: id()!,
          privateKey: key().trim(),
          replaceWebhookUrl: replace,
        });
        props.onDone(
          r.installations_unavailable
            ? [`Registered. GitHub did not list the installations: ${r.installations_unavailable}`]
            : installationLines(r.installations),
          r.app.app_id,
          r.installations,
        );
      } catch (e) {
        if (e instanceof WebhookUrlDiffers) {
          setDiffers(e);
          return;
        }
        throw e;
      }
    });

  return (
    <Modal
      eyebrow={`${props.org} · connections`}
      title="Register GitHub App"
      purpose="Use the organization's own GitHub App for its connections. Create the App on GitHub first."
      busy={work.busy("")}
      onClose={() => props.onCancel()}
      footer={
        <>
          <Show when={work.failure("")}>
            <ModalMessage>{work.failure("")}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={() => props.onCancel()} disabled={work.busy("")}>
            Cancel
          </button>
          <Show
            when={differs()}
            fallback={
              <BusyButton
                class="btn btn-primary"
                type="button"
                busy={work.busy("")}
                busyLabel="Registering…"
                disabled={!ready()}
                onClick={() => void register(false)}
              >
                Register App
              </BusyButton>
            }
          >
            <BusyButton
              class="btn btn-danger"
              type="button"
              busy={work.busy("")}
              busyLabel="Registering…"
              onClick={() => void register(true)}
            >
              Replace webhook URL and register
            </BusyButton>
          </Show>
        </>
      }
    >
      <ModalSection title="The App on GitHub">
        <p class="subtle">
          On GitHub, create the App with its webhook active and posting to{" "}
          <span class="mono url">{props.webhookUrl}</span>, with the permissions and events in the
          docs. Then generate a private key.
        </p>
      </ModalSection>
      <ModalSection title="App ID">
        <Field id="gha-id" label="App ID" required help="On the App's General page on GitHub.">
          <Input mono placeholder="123456" value={appId()} onValue={setAppId} />
        </Field>
      </ModalSection>
      <ModalSection title="Private key">
        <Field
          id="gha-key"
          label="Private key (.pem)"
          required
          error={keyProblem()}
          help="Stored encrypted and never displayed again."
        >
          <Textarea mono rows={6} placeholder="-----BEGIN RSA PRIVATE KEY-----" value={key()} onValue={setKey} />
        </Field>
      </ModalSection>
      <Show when={differs()}>
        {(d) => (
          <ModalSection title="Webhook URL">
            <p>
              The App's webhook posts to <span class="mono url">{d().currentUrl}</span>. Registering it
              here points it at <span class="mono url">{props.webhookUrl}</span>, and the old URL stops
              getting the App's events.
            </p>
          </ModalSection>
        )}
      </Show>
    </Modal>
  );
}

function ReplaceKey(props: { org: string; app: OrgGithubApp; onDone: () => void; onCancel: () => void }) {
  const [key, setKey] = createSignal("");
  const work = useBusy();
  const keyProblem = () => privateKeyProblem(key());
  const replace = () =>
    work.run("", async () => {
      await replaceGithubAppKey(props.org, props.app.app_id, key().trim());
      props.onDone();
    });
  return (
    <Modal
      size="narrow"
      eyebrow={`${props.org} · ${props.app.name || props.app.slug}`}
      title="Replace private key"
      purpose="GitHub must take the new key as this App's. Delete the old key on GitHub afterwards."
      busy={work.busy("")}
      onClose={() => props.onCancel()}
      footer={
        <>
          <Show when={work.failure("")}>
            <ModalMessage>{work.failure("")}</ModalMessage>
          </Show>
          <button class="btn btn-ghost" type="button" onClick={() => props.onCancel()} disabled={work.busy("")}>
            Cancel
          </button>
          <BusyButton
            class="btn btn-primary"
            type="button"
            busy={work.busy("")}
            busyLabel="Replacing key…"
            disabled={key().trim() === "" || keyProblem() != null}
            onClick={() => void replace()}
          >
            Replace key
          </BusyButton>
        </>
      }
    >
      <Field id="gha-new-key" label="New private key (.pem)" required error={keyProblem()}>
        <Textarea mono rows={6} value={key()} onValue={setKey} />
      </Field>
    </Modal>
  );
}
