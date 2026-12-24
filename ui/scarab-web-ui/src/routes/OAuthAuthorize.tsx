// Connect an app to a plugin endpoint: the page an app such as claude.ai
// opens as its authorization endpoint (`/oauth/authorize`).
//
// The server checks the request first (the app's metadata document, read
// only from a host your org's admins allow; the endpoint; your role) and
// says what to show. The page names the host the app's document came from,
// never a name the app chose, the plugin installation and endpoint, and
// every operation the app would get. Connecting asks for your passkey each
// time; the confirmation covers exactly this app, endpoint and operations.
// A native app (Claude Code, for one) returns to a port on this computer,
// and the page says so.
// Approving a gate is never offered.
//
// The page's first line is a warning: an outsider can start a connection in
// an app of their own and send somebody this page's link. A readable address
// can also be pointed at another plugin while the page is open; the server
// then grants nothing, and the page shows what it points at now.
import { For, Show, createResource, createSignal } from "solid-js";
import {
  consentToAuthorization,
  describeAuthorizationRequest,
  EndpointMovedError,
  type OAuthAuthorization,
} from "../api/client";
import { authorizationParams, deniedRedirect, loopbackLabel } from "../connected-apps";
import { roleName } from "../identities";
import BusyButton, { untilShownAgain, useAction } from "../components/BusyButton";
import Icon from "../components/Icon";
import { Checkbox } from "../components/Field";

export default function OAuthAuthorize() {
  const parsed = authorizationParams(window.location.search);
  const [request, { refetch }] = createResource(
    () => (parsed.ok ? parsed.params : null),
    (params) => describeAuthorizationRequest(params),
  );
  const [chosen, setChosen] = createSignal<string[] | null>(null);
  const [error, setError] = createSignal<string | null>(null);

  const selected = (r: OAuthAuthorization) =>
    chosen() ?? r.operations.filter((o) => o.selected).map((o) => o.id);
  const toggle = (r: OAuthAuthorization, id: string, on: boolean) => {
    const cur = selected(r).filter((o) => o !== id);
    setChosen(on ? [...cur, id] : cur);
  };

  const connecting = useAction(async (r: OAuthAuthorization) => {
    if (!parsed.ok) return;
    setError(null);
    try {
      window.location.assign(await consentToAuthorization(parsed.params, r, selected(r)));
    } catch (e) {
      if (e instanceof EndpointMovedError) {
        setChosen(null);
        await refetch();
        setError(
          "The address was pointed at another plugin while this page was open, so nothing was granted. " +
            "The page now shows where it leads. Check it before you authorize.",
        );
        return;
      }
      setError(e instanceof Error ? e.message : "Could not connect the app.");
      return;
    }
    // The browser is leaving for the app: the button stays busy until the
    // page goes, or until Back shows this page again.
    await untilShownAgain();
  });
  const busy = connecting.busy;
  /** What the server said last, kept while it is asked again. */
  const shown = () => (request.error ? undefined : request.latest);

  const deny = (r: OAuthAuthorization) => {
    if (!parsed.ok) return;
    window.location.assign(deniedRedirect(r.redirect_uri, parsed.params.state));
  };

  return (
    <section class="page">
      <div class="page-head">
        <h1>
          <Show when={shown()} fallback="Connect an app">
            {(r) => `Connect ${r().client_host} to ${r().org}?`}
          </Show>
        </h1>
      </div>
      <p class="consent-warn">
        <b>Only continue if you started this yourself.</b> If someone sent you this link, you would be
        giving them your access.
      </p>

      <Show when={!parsed.ok}>
        <div class="panel">
          <div class="secrets-body">
            <p class="error">{parsed.ok ? "" : parsed.error}</p>
          </div>
        </div>
      </Show>
      <Show when={request.error}>
        <div class="panel">
          <div class="secrets-body">
            <p class="error">
              {request.error instanceof Error ? request.error.message : "The request cannot be checked."}
            </p>
            <p class="subtle">
              <small>Nothing was granted. Go back to the app and try again, or ask an org admin.</small>
            </p>
          </div>
        </div>
      </Show>

      <Show when={shown()}>
        {(r) => (
          <div class="panel">
            <div class="panel-h">
              <span>
                <Icon icon="shield-check" size={13} /> {r().client_host}
              </span>
            </div>
            <div class="secrets-body">
              <p>
                It will act as you, through plugin <span class="mono">{r().installation_name}</span> in{" "}
                <span class="mono">{r().org}</span>.
              </p>
              <dl class="step-up-summary">
                <dt>App</dt>
                <dd>
                  <span class="mono">{r().client_host}</span>{" "}
                  <span class="subtle">(where its description was read: {r().client_id})</span>
                </dd>
                <dt>Plugin</dt>
                <dd>
                  <span class="mono">{r().installation_name}</span>{" "}
                  <span class="subtle">
                    ({r().plugin} in {r().org}, endpoint <span class="mono">{r().endpoint_path}</span>)
                  </span>
                </dd>
                <dt>Acts as</dt>
                <dd>you, up to {roleName(r().role)} in {r().org}, and never above what you hold at each call</dd>
                <dt>May</dt>
                <dd>
                  <Show
                    when={r().operations.length > 0}
                    fallback={<span class="subtle">nothing beyond talking to the plugin</span>}
                  >
                    <div class="tok-ops">
                      <For each={r().operations}>
                        {(o) => (
                          <Checkbox
                            checked={selected(r()).includes(o.id)}
                            onChecked={(on) => toggle(r(), o.id, on)}
                            label={
                              <>
                                <span class="mono">{o.id}</span>: {o.label}
                              </>
                            }
                          />
                        )}
                      </For>
                    </div>
                  </Show>
                </dd>
              </dl>
              <Show when={loopbackLabel(r().redirect_uri)}>
                {(where) => (
                  <p>
                    Returns to a program on this computer (<span class="mono">{where()}</span>).
                    Continue only if you started this sign-in from an app on this computer.
                  </p>
                )}
              </Show>
              <p class="subtle">
                <small>
                  Logs can hold text outsiders wrote, and may hold the end of a secret that a step
                  printed. The app can never approve a gate. You can
                  disconnect it under Account settings › Connected apps.
                </small>
              </p>
              <Show when={error()}>
                <p class="error">{error()}</p>
              </Show>
              <div class="secrets-actions">
                <button class="btn btn-ghost" type="button" disabled={busy()} onClick={() => deny(r())}>
                  Cancel
                </button>
                <BusyButton
                  class="btn btn-primary"
                  type="button"
                  busy={busy()}
                  busyLabel="Authorizing…"
                  onClick={() => void connecting.run(r())}
                >
                  Authorize with passkey
                </BusyButton>
              </div>
            </div>
          </div>
        )}
      </Show>
    </section>
  );
}
