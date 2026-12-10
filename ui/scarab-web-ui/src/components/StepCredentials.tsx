// What a plugin that provides step credentials was approved to do, as the
// install review, the installed plugin's page and the upgrade dialog show it:
// the lines of its step credential registration, and the values in its
// requests that the plugin chooses itself.
import { For, Show } from "solid-js";

/** The values in the plugin's exchange requests that the plugin chooses.
 *  Scarab checks only their patterns, so an admin is warned. Shows nothing
 *  when there are none. */
export function PluginChosenValues(props: { lines: readonly string[] }) {
  return (
    <Show when={props.lines.length > 0}>
      <p class="plg-warn">
        The plugin chooses these values. Scarab checks only that each matches the pattern the
        plugin's step credential registration gives it:
      </p>
      <ul class="plg-review-list">
        <For each={props.lines}>{(line) => <li class="mono">{line}</li>}</For>
      </ul>
    </Show>
  );
}

/** The step credential registration: what the plugin does with it, its
 *  lines (settings, exchange requests, variables), then the values it
 *  chooses. */
export function StepCredentialLines(props: { lines: readonly string[]; pluginChosen: readonly string[] }) {
  return (
    <>
      <p class="subtle">
        It makes the cloud credentials of the certificate identities that name it. Scarab signs a
        certificate for a key it holds, and it may send the cloud only the requests listed here,
        through its passthrough connection. The Step gets the credential and the variables listed
        here, never the certificate.
      </p>
      <ul class="plg-review-list">
        <For each={props.lines}>{(line) => <li class="mono">{line}</li>}</For>
      </ul>
      <PluginChosenValues lines={props.pluginChosen} />
    </>
  );
}
