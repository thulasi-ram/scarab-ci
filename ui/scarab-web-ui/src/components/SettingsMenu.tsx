// The menu of a settings page and its main column: account and organization
// settings (routes/Settings.tsx) and a repository's Settings tab
// (RepoSettings.tsx). The menu is a list of links at the left; under ~900px
// it is a dropdown above the section.
import { Index, Show, type JSX } from "solid-js";
import { useNavigate } from "@solidjs/router";
import SearchSelect from "./SearchSelect";

export default function SettingsMenu(props: {
  /** The navigation's name, for assistive technology. */
  label: string;
  heading: string;
  items: readonly {
    href: string;
    label: string;
    /** The heading over it; items of one group follow each other. */
    group?: string;
    /** How many things wait in the section; 0 shows nothing. */
    count?: number;
  }[];
  /** The `href` of the item in view; null when none is. */
  active: string | null;
  /** Above the heading: the org dropdown. It stays on a narrow screen. */
  top?: JSX.Element;
  /** The main column: the section in view. */
  children: JSX.Element;
}) {
  const nav = useNavigate();
  return (
    <div class="settings">
      <nav class="settings-nav" aria-label={props.label}>
        <div class="settings-nav-group">
          {props.top}
          <Show when={!props.items[0]?.group}>
            <div class="settings-nav-h">{props.heading}</div>
          </Show>
          {/* By place, so a link that was clicked keeps the focus when the
              list is built again with other addresses. A plain anchor: the
              router's own link compares paths, and a repository's sections
              differ in their query. */}
          <Index each={props.items}>
            {(item, i) => (
              <>
              <Show when={item().group && item().group !== props.items[i - 1]?.group}>
                <div class="settings-nav-sub">{item().group}</div>
              </Show>
              <a
                href={item().href}
                class="settings-nav-link"
                classList={{ on: props.active === item().href }}
                aria-current={props.active === item().href ? "page" : undefined}
              >
                {item().label}
                <Show when={item().count}>
                  {(n) => (
                    <span class="settings-nav-n">
                      {n()}
                      <span class="sr-only"> waiting</span>
                    </span>
                  )}
                </Show>
              </a>
              </>
            )}
          </Index>
        </div>
      </nav>

      <div class="settings-main">
        <Show when={props.items.length > 0}>
          <div class="settings-select">
            <SearchSelect
              class="ss-block"
              aria-label={`${props.label} section`}
              search={false}
              value={props.active ?? ""}
              onChange={(href) => nav(href)}
              options={props.items.map((item) => ({
                value: item.href,
                label: item.count ? `${item.label} (${item.count})` : item.label,
                group: item.group,
              }))}
            />
          </div>
        </Show>
        {props.children}
      </div>
    </div>
  );
}
