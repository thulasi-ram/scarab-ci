// What adding a forge connection asks, in the Add forge connection dialog and
// on the New organization page: which forge, then the steps to install the
// GitHub App, or the Forgejo form.
import { createSignal, For, Show, type JSX } from "solid-js";
import { A } from "@solidjs/router";
import { createConnection, type GithubApp } from "../api/client";
import { orgNameProblem } from "../connections";
import { orgPageHref } from "../org-page";
import BusyButton, { useAction } from "./BusyButton";
import { Field, Input } from "./Field";
import Icon from "./Icon";
import SecretInput from "./SecretInput";

/** Where the docs describe setting up the GitHub App and adding connections. */
export const CONNECTIONS_DOCS =
  "https://thulasi-ram.github.io/scarab-ci/get-started/deploy-helm/#forge-connections";

export type Forge = "github" | "forgejo";

/** Which forge a new connection is on. */
export function ForgePicker(props: { value: Forge | null; onPick: (f: Forge) => void; disabled?: boolean }) {
  const choices: { id: Forge; name: string; how: string }[] = [
    { id: "github", name: "GitHub", how: "Install the Scarab App on the account" },
    { id: "forgejo", name: "Forgejo or Codeberg", how: "Instance URL and an access token" },
  ];
  return (
    <div class="sec-pick" role="radiogroup" aria-label="Forge">
      <For each={choices}>
        {(c) => (
          <label classList={{ on: props.value === c.id }}>
            <input
              type="radio"
              name="add-conn-forge"
              value={c.id}
              checked={props.value === c.id}
              disabled={props.disabled}
              onChange={() => props.onPick(c.id)}
            />
            <span class="conn-forge">
              <b>{c.name}</b>
              <span class="subtle">{c.how}</span>
            </span>
          </label>
        )}
      </For>
    </div>
  );
}

/** The steps that add a GitHub connection: install the App on the account,
 *  then come back and enable repositories. With `org`, the account is that
 *  org's; without it (New organization), the installation creates the org. */
export function GithubInstallSteps(props: {
  org?: string;
  app: GithubApp | undefined;
  loading: boolean;
  failed: boolean;
}) {
  const noApp = () => props.app != null && !props.app.app_mode;
  const noLink = () => props.failed || (props.app?.app_mode === true && !props.app.install_url);
  return (
    <Show
      when={!noApp()}
      fallback={
        <p class="dlg-text">
          This server has no GitHub App, so GitHub connections cannot be added. An operator creates
          the App and gives the server its id (<span class="mono">SCARAB_GITHUB_APP_ID</span>) and
          private key. The docs list the settings the App needs.
        </p>
      }
    >
      <ol class="conn-steps">
        <li>
          <span>Open the Scarab App's install page on GitHub.</span>
          <Show when={props.loading}>
            <span class="subtle">
              <small>asking GitHub for the App's page…</small>
            </span>
          </Show>
          <Show when={props.app?.install_url}>
            {(url) => (
              <a class="btn btn-primary btn-sm conn-install" href={url()} target="_blank" rel="noreferrer">
                Install on GitHub →
              </a>
            )}
          </Show>
          <Show when={noLink()}>
            <span class="subtle">
              <small>
                Could not get the App's page
                {props.app?.unavailable_reason ? `: ${props.app.unavailable_reason}` : ""}. Open it
                from the App's settings on GitHub: Settings › Developer settings › GitHub Apps ›
                Install App.
              </small>
            </span>
          </Show>
        </li>
        <Show
          when={props.org}
          fallback={
            <>
              <li>
                Pick the account that owns the repositories. The installation creates the
                organization in Scarab, with the account's name.
              </li>
              <li>Choose all repositories or only the ones Scarab may build, then Install.</li>
              <li>
                Come back here and press Check for the organization. It opens the new
                organization's Connections.
              </li>
              <li>
                Enable the repositories Scarab should build on the organization page. Installing
                the App enables none of them.
              </li>
            </>
          }
        >
          {(org) => (
            <>
              <li>
                Pick the account <b class="mono">{org()}</b>. The connection serves only
                repositories that account owns.
              </li>
              <li>Choose all repositories or only the ones Scarab may build, then Install.</li>
              <li>
                Come back here and press Done. The installation registers the connection, and it
                is listed on this page.
              </li>
              <li>
                Enable the repositories Scarab should build on the{" "}
                <A href={orgPageHref(org())}>organization page</A>. Installing the App enables none
                of them.
              </li>
            </>
          )}
        </Show>
      </ol>
    </Show>
  );
}

/**
 * The Forgejo/Codeberg connection form: the org it serves, an instance URL and
 * an access token. Returns its sections, its Add button and its state, so the
 * Add forge connection dialog and the New organization page each lay them out
 * their own way.
 *
 * Forgejo-only by construction — a GitHub form would be a lie (the server
 * refuses it, because installing the App is the registration). The token is
 * masked as it is typed and write-only end to end: it is posted once and the server
 * stores it under a handle it generates itself, so there is no code path, here or
 * on the server, that can render it back.
 *
 * With `org`, the org is fixed (the org page it was opened from) and not asked;
 * without it, the caller names a new org (the New organization page).
 */
export function forgejoForm(props: {
  org?: string;
  Sec: (p: { title: string; children: JSX.Element }) => JSX.Element;
  onSaved: (org: string) => void | Promise<void>;
}) {
  const [newOrg, setNewOrg] = createSignal("");
  const [baseUrl, setBaseUrl] = createSignal("");
  const [token, setToken] = createSignal("");

  const org = () => props.org ?? newOrg().trim();
  const orgProblem = () => (props.org ? null : orgNameProblem(newOrg()));
  const ready = () =>
    orgProblem() == null && baseUrl().trim().length > 0 && token().trim().length > 0;

  const adding = useAction(async () => {
    await createConnection({
      kind: "forgejo",
      org: org(),
      base_url: baseUrl().trim(),
      credential: token().trim(),
    });
    await props.onSaved(org());
  });
  const saving = adding.busy;
  const error = adding.failure;

  const Sec = props.Sec;
  const sections = (
    <>
      <Show when={!props.org}>
        <Sec title="Organization">
          <Field
            id="conn-org"
            label="Forge account that owns the repositories"
            required
            error={newOrg().trim() !== "" ? orgProblem() : null}
          >
            <Input mono placeholder="acme" value={newOrg()} onValue={setNewOrg} />
          </Field>
        </Sec>
      </Show>
      <Sec title="Forgejo instance">
        <Field id="conn-url" label="Instance URL" required>
          <Input mono placeholder="https://codeberg.org" value={baseUrl()} onValue={setBaseUrl} />
        </Field>
      </Sec>
      <Sec title="Access token">
        <Field
          id="conn-token"
          label="Token"
          required
          help="It needs repository read and webhook administration on the repositories you intend to build. It is stored encrypted and never displayed again."
        >
          <SecretInput
            oneLine
            placeholder="token (write-only)"
            value={token()}
            onValue={setToken}
            disabled={saving()}
          />
        </Field>
      </Sec>
    </>
  );
  const add = (
    <BusyButton
      class="btn btn-primary"
      type="button"
      busy={saving()}
      busyLabel="Adding connection…"
      disabled={!ready()}
      onClick={() => void adding.run()}
    >
      <Icon icon="plus" size={14} /> Add connection
    </BusyButton>
  );
  return { sections, add, saving, error };
}
