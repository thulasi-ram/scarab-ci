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
import { relTime } from "../fmt";
import BusyButton, { useBusy } from "./BusyButton";
import Chips from "./Chips";
import ConfirmDestructive from "./ConfirmDestructive";
import { Field, Input, Textarea } from "./Field";
import Icon from "./Icon";
import Modal, { ModalMessage, ModalSection } from "./Modal";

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
  const [notes, setNotes] = createSignal<string[]>([]);
  const [held, setHeld] = createSignal<{ appId: number; r: AppInstallationResult }[]>([]);
  const acts = useBusy();
  const rows = () => (apps.error ? [] : (apps()?.apps ?? []));

  const sync = (appId: number, confirm?: number) =>
    acts.run(confirm == null ? `sync-${appId}` : `confirm-${appId}-${confirm}`, async () => {
      const r = await syncGithubApp(props.org, appId, confirm);
      setHeld(needingConfirmation(r.installations).map((i) => ({ appId, r: i })));
      setNotes(
        r.installations_unavailable
          ? [`GitHub did not list the installations: ${r.installations_unavailable}`]
          : r.installations.length > 0
            ? installationLines(r.installations)
            : ["GitHub lists no installation of this App."],
      );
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

  return (
    <div class="panel">
      <div class="panel-h">
        <span>
          GitHub Apps · {props.org} <span class="tok-count">{rows().length}</span>
        </span>
        <button class="btn btn-sm" onClick={() => setRegistering(true)}>
          <Icon icon="plus" size={14} /> Register GitHub App
        </button>
      </div>
      <div class="secrets-body">
        <Show when={apps.error}>
          <p class="error">Could not load the GitHub Apps.</p>
        </Show>
        <Show when={rows().length > 0}>
          <div class="table-scroll">
            <table class="table lib-table conn-table" aria-label="GitHub Apps">
              <thead>
                <tr>
                  <th>App</th>
                  <th>State</th>
                  <th>Connections</th>
                  <th>Registered</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                <For each={rows()}>
                  {(a) => (
                    <tr>
                      <td>
                        <a class="oenv-link" href={a.html_url} target="_blank" rel="noreferrer">
                          {a.name || a.slug}
                        </a>
                        <span class="conn-id mono">{a.app_id}</span>
                      </td>
                      <td class="keep">
                        <Chips chips={githubAppChips(a)} />
                      </td>
                      <td class="mono">{a.connections.join(", ") || "none"}</td>
                      <td>
                        {relTime(a.registered_at)} by <span class="mono">{a.registered_by}</span>
                      </td>
                      <td class="acts keep">
                        <a class="btn btn-ghost btn-sm" href={a.install_url} target="_blank" rel="noreferrer">
                          Install
                        </a>
                        <BusyButton
                          class="btn btn-ghost btn-sm"
                          busy={acts.busy(`sync-${a.app_id}`)}
                          busyLabel="Looking…"
                          onClick={() => void sync(a.app_id)}
                        >
                          Find installations
                        </BusyButton>
                        <BusyButton
                          class="btn btn-ghost btn-sm"
                          busy={acts.busy(`rotate-${a.app_id}`)}
                          busyLabel="Rotating…"
                          onClick={() => void rotate(a)}
                        >
                          Rotate webhook secret
                        </BusyButton>
                        <button class="btn btn-ghost btn-sm" onClick={() => setReplacing(a)}>
                          Replace key
                        </button>
                        <button class="btn btn-ghost btn-sm" onClick={() => setRemoving(a)}>
                          Remove
                        </button>
                      </td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </div>
        </Show>
        <For each={rows().flatMap((a) => [acts.failure(`sync-${a.app_id}`), acts.failure(`rotate-${a.app_id}`)])}>
          {(f) => (
            <Show when={f}>
              <p class="error">{f}</p>
            </Show>
          )}
        </For>
        <For each={notes()}>{(n) => <p class="subtle">{n}</p>}</For>
        <For each={held()}>
          {(h) => (
            <div class="run-toolbar">
              <span class="subtle">{confirmationLine(h.r)}</span>
              <BusyButton
                class="btn btn-sm"
                busy={acts.busy(`confirm-${h.appId}-${h.r.installation_id}`)}
                busyLabel="Registering…"
                onClick={() => void sync(h.appId, h.r.installation_id)}
              >
                Register this installation
              </BusyButton>
            </div>
          )}
        </For>
        <For each={held().map((h) => acts.failure(`confirm-${h.appId}-${h.r.installation_id}`))}>
          {(f) => (
            <Show when={f}>
              <p class="error">{f}</p>
            </Show>
          )}
        </For>
        <p class="subtle">
          <small>
            Register the organization's own GitHub App to have its connections use that App instead
            of the server's. Its webhook must post to{" "}
            <span class="mono url">{apps()?.webhook_url ?? "this server's /webhooks/github"}</span>.
          </small>
        </p>
      </div>
      <Show when={registering()}>
        <RegisterGithubApp
          org={props.org}
          webhookUrl={apps()?.webhook_url ?? ""}
          onDone={(lines, appId, installations) => {
            setNotes(lines);
            // An installation known to be the org's only by its login waits
            // for the admin: the same confirm buttons as Find installations.
            setHeld(needingConfirmation(installations).map((r) => ({ appId, r })));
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
      <ModalSection n={1} title="The App on GitHub">
        <p class="subtle">
          On GitHub, create the App with its webhook active and posting to{" "}
          <span class="mono url">{props.webhookUrl}</span>, with the permissions and events in the
          docs. Then generate a private key.
        </p>
      </ModalSection>
      <ModalSection n={2} title="App ID">
        <Field id="gha-id" label="App ID" required help="On the App's General page on GitHub.">
          <Input mono placeholder="123456" value={appId()} onValue={setAppId} />
        </Field>
      </ModalSection>
      <ModalSection n={3} title="Private key">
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
          <ModalSection n={4} title="Webhook URL">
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
