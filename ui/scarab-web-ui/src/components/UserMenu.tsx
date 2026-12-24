// The signed-in identity: an avatar showing initials, opening a
// dropdown with the principal's name, handle, and role, plus sign-out. Driven
// by the real `GET /v1/me` — no more hardcoded placeholder.
import { createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { A, useLocation } from "@solidjs/router";
import Icon from "./Icon";
import { logout } from "../api/client";
import { me } from "../session";
import { roleName } from "../identities";
import { theme, toggleTheme } from "../theme";
import { settingsMenu, type SettingsGroupKind } from "../settings-nav";
import BusyButton, { useAction } from "./BusyButton";
import Pill from "./Pill";

const MENU_ICONS: Record<SettingsGroupKind, string> = {
  account: "user",
  org: "settings",
};

/** Initials from a display name ("Thulasi Ram" → "TR") or handle ("t.ram" → "T"). */
function initials(name: string): string {
  const parts = name.trim().split(/[\s._-]+/).filter(Boolean);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return (parts[0]?.[0] ?? "?").toUpperCase();
}

export default function UserMenu() {
  const [open, setOpen] = createSignal(false);
  const location = useLocation();
  let root: HTMLDivElement | undefined;

  const label = () => me()?.display_name || me()?.handle || "";
  const signingOut = useAction(logout);

  onMount(() => {
    const onDoc = (e: MouseEvent) => {
      if (root && !root.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && setOpen(false);
    document.addEventListener("click", onDoc);
    document.addEventListener("keydown", onKey);
    onCleanup(() => {
      document.removeEventListener("click", onDoc);
      document.removeEventListener("keydown", onKey);
    });
  });

  return (
    <div class="usermenu" ref={root}>
      <button
        class="avatar"
        type="button"
        title={label()}
        aria-haspopup="menu"
        aria-expanded={open()}
        onClick={() => setOpen((v) => !v)}
      >
        <Show when={label()} fallback={<span class="avatar-init">·</span>}>
          <span class="avatar-init">{initials(label())}</span>
        </Show>
      </button>
      <Show when={open() && me()}>
        {(user) => (
          <div class="usermenu-pop" role="menu">
            <div class="um-head">
              <span class="avatar um-avatar" aria-hidden="true">
                <span class="avatar-init">{initials(label())}</span>
              </span>
              <div class="um-id">
                <div class="um-name">{user().display_name ?? user().handle}</div>
                <div class="um-sub mono">{user().handle}</div>
              </div>
            </div>
            <div class="um-roles">
              {user().roles.map((r) => (
                <Pill tone="accent" look="tint">{roleName(r)}</Pill>
              ))}
            </div>
            {/* Settings (git-bug 734ffa1): one entry per settings page,
                since each page lists only its own sections. Account
                settings for everyone; Organization settings for an org
                admin, opening the org in view when they administer it, and
                for a global admin with no org, the New organization page. */}
            <For each={settingsMenu(user(), location.pathname)}>
              {(entry) => (
                <A
                  href={entry.href}
                  class="um-item um-link"
                  role="menuitem"
                  onClick={() => setOpen(false)}
                >
                  <Icon icon={MENU_ICONS[entry.kind]} size={14} />
                  {entry.label}
                </A>
              )}
            </For>
            <A href="/about" class="um-item um-link" role="menuitem" onClick={() => setOpen(false)}>
              <Icon icon="info" size={14} />
              About Scarab
            </A>
            {/* Says what the click DOES, not what the theme currently is — the
                top-bar toggle it replaces could lean on a sun/moon crossfade
                to carry that, and a text row cannot. Leaves the menu open, so
                the change is visible where it was made. */}
            <button
              class="um-item"
              type="button"
              role="menuitem"
              onClick={toggleTheme}
            >
              <Icon icon={theme() === "dark" ? "sun" : "moon"} size={14} />
              {theme() === "dark" ? "Switch to light" : "Switch to dark"}
            </button>
            {/* The icon set carries no sign-out glyph, so this row keeps an
                empty slot of the same width rather than letting its label sit
                a gap to the left of the two above it. */}
            <BusyButton
              class="um-item"
              type="button"
              role="menuitem"
              busy={signingOut.busy()}
              busyLabel="Signing out…"
              onClick={() => void signingOut.run()}
            >
              <span class="um-icon-slot" aria-hidden="true" />
              Sign out
            </BusyButton>
            <Show when={signingOut.failure()}>
              {(text) => (
                <p class="error" role="alert">
                  {text()}
                </p>
              )}
            </Show>
          </div>
        )}
      </Show>
    </div>
  );
}
