// The sign-in screen.
//
// Rendered by Layout in place of the entire app shell whenever there is no
// session, so it covers every route without touching the router: an expired
// session on a deep link lands here rather than on a page full of failed
// loads.
//
// The button is a plain <a>, not a router link, on purpose. `/v1/auth/login`
// is a SERVER route that 302s to the identity provider — client-side routing
// would try to match it against the SPA's routes and render nothing.
//
// With ONE provider the wording stays provider-agnostic: the provider is
// whatever the operator configured (GitHub, Forgejo, Dex, Keycloak — identity
// is forge-agnostic), so the button says where you are going, not
// who is at the other end. With SEVERAL the person has to choose,
// so each gets a button naming it — the default one first.
import { For, Show, createResource } from "solid-js";
import markInk from "./assets/brand/scarab.svg";
import markCream from "./assets/brand/scarab-dark.svg";
import { listAuthProviders, signInPage } from "./api/client";
import { loginChoices, signInRefusal } from "./identities";

export default function Login() {
  const [providers] = createResource(listAuthProviders);
  const [page] = createResource(signInPage);
  // Come back to the page that needed the sign-in (a confirmation link, say).
  const refusal = signInRefusal(window.location.search);
  const choices = () =>
    loginChoices(
      providers() ?? [],
      refusal ? undefined : window.location.pathname + window.location.search,
    );
  return (
    <div class="login">
      <div class="login-card">
        <img class="login-emblem login-emblem--light" src={markInk} alt="" width={94} height={64} />
        <img class="login-emblem login-emblem--dark" src={markCream} alt="" width={94} height={64} />
        <h1 class="login-title">Scarab</h1>
        <p class="login-sub">
          A run is durable state. Sign in to see them.
        </p>
        <Show when={refusal}>
          <p class="error" role="alert">
            {refusal}
          </p>
        </Show>
        <div class="login-choices">
          <For each={choices()}>
            {(c) => (
              <a
                class={`btn ${c.primary ? "btn-primary" : "btn-ghost"} login-btn`}
                href={c.href}
                rel="nofollow"
              >
                {c.label}
              </a>
            )}
          </For>
        </div>
        <p class="login-note">
          You'll be redirected to your identity provider and back.
        </p>
        <Show when={page()?.privacy_notice_url}>
          {(url) => (
            <p class="login-note">
              <a href={url()} target="_blank" rel="noreferrer">
                Privacy notice
              </a>
            </p>
          )}
        </Show>
      </div>
    </div>
  );
}
