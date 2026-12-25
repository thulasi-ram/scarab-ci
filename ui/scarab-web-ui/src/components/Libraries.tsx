// Libraries: the Settings section listing an org's installed libraries, one
// row each, with the ref and commit it was fetched at, its state tags and a
// link to its own page.
//
// Install, beside the page title, opens a dialog for the source; the file is
// then read and reviewed on its own page (`…/settings/libraries/review`,
// routes/LibraryReview.tsx) before it is installed. Everything done to one
// installation (upgrade, trust its source, yank, remove) is on its manage
// page (`…/settings/libraries/<id>/manage`,
// routes/LibraryManage.tsx).
//
// Two things belong to the org and not to one installation, so they stay
// here: a yank of a library with no installation at all (each library's
// manage page lists the yanks of its own versions, earlier ones included),
// and the sources the org trusts, of which one that no installation comes
// from is stopped here. Lifting a yank asks for a step-up; stopping trust
// does not.
import { createResource, createSignal, For, Show } from "solid-js";
import { A } from "@solidjs/router";
import { listLibraries, untrustLibrarySource, unyankLibrary, type TrustedSource } from "../api/client";
import {
  libraryChips,
  libraryId,
  libraryManageHref,
  removedLibraryYanks,
  shortHash,
  grantLabel,
  untrustEffect,
  versionLabel,
} from "../libraries";
import { relTime, absTime } from "../fmt";
import BusyButton, { useBusy } from "./BusyButton";
import Chips from "./Chips";
import FetchedAt from "./FetchedAt";
import Icon from "./Icon";
import InstallLibraryDialog from "./LibraryInstall";
import { ConfirmAction } from "./ConfirmDestructive";
import { DetailItem, DetailRow, DetailRows } from "./DetailRows";
import PageAction from "./PageAction";
import { Section } from "./Section";
import TrustedSources from "./TrustedSources";

export default function Libraries(props: { org: string }) {
  const [epoch, setEpoch] = createSignal(0);
  const [libs] = createResource(
    () => ({ org: props.org, epoch: epoch() }),
    (k) => listLibraries(k.org),
  );
  const [installing, setInstalling] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [notice, setNotice] = createSignal<string | null>(null);
  const [untrusting, setUntrusting] = createSignal<TrustedSource | null>(null);
  const reload = () => setEpoch((e) => e + 1);

  const data = () => (libs.error ? undefined : libs());
  const unavailable = () => !libs.loading && !libs.error && libs() === null;
  const rows = () => data()?.installations ?? [];
  const trusted = () => data()?.trusted_sources ?? [];
  const yanks = () => removedLibraryYanks(data()?.yanks ?? [], rows());

  // One yank at a time per version; the others stay usable.
  const unyanking = useBusy();
  const unyank = (hash: string) =>
    void unyanking.run(hash, async () => {
      setError(null);
      setNotice(null);
      try {
        await unyankLibrary(props.org, hash);
        setNotice(`Version ${shortHash(hash)} can run again.`);
        reload();
      } catch (e) {
        setError(e instanceof Error ? e.message : "Could not lift the yank.");
      }
    });

  return (
    <>
      <Show when={!unavailable()}>
        <PageAction>
          <button class="btn btn-primary btn-sm" onClick={() => setInstalling(true)}>
            <Icon icon="plus" size={14} /> Install library
          </button>
        </PageAction>
      </Show>
      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <Show when={notice()}>
        <p class="notice-ok">{notice()}</p>
      </Show>
      <div class="panel">
        <Show when={!libs.error} fallback={<p class="error panel-note">Could not load the org's libraries.</p>}>
          <Show when={!libs.loading || data()} fallback={<p class="empty panel-note">loading…</p>}>
            <Show
              when={!unavailable()}
              fallback={<p class="empty panel-note">This server does not manage libraries.</p>}
            >
              <Show
                when={rows().length > 0}
                fallback={
                  <p class="empty panel-note">
                    No libraries installed. A library is a file of Steps that a Pipeline runs with{" "}
                    <span class="mono">invoke: lib:&lt;name&gt;</span>. Choose Install library to read one from a
                    forge.
                  </p>
                }
              >
                <div class="table-scroll">
                  <table class="table lib-table fold" aria-label="Installed libraries">
                    <thead>
                      <tr>
                        <th>Library</th>
                        <th>Ref</th>
                        <th>State</th>
                        <th>Installed</th>
                        <th />
                      </tr>
                    </thead>
                    <tbody>
                      <For each={rows()}>
                        {(l) => (
                          <tr classList={{ dead: !!l.yanked }}>
                            <td>
                              <A class="mono oenv-link" href={libraryManageHref(props.org, l)}>
                                {libraryId(l)}
                              </A>
                            </td>
                            <td>
                              <FetchedAt v={l} />
                            </td>
                            <td class="keep">
                              <Chips chips={libraryChips(l, trusted())} />
                            </td>
                            <td data-th="Installed by" title={absTime(l.installed_at)}>
                              <span class="mono">{l.installed_by}</span>,{" "}
                              <span class="subtle nowrap">{relTime(l.installed_at)}</span>
                            </td>
                            <td class="acts keep">
                              <A class="row-act" href={libraryManageHref(props.org, l)}>
                                Manage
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

      <Show when={yanks().length > 0}>
        <Section title="Yanks of removed libraries">
          <DetailRows list="Yanks of removed libraries">
            <For each={yanks()}>
              {(y) => (
                <DetailItem>
                  <DetailRow
                    label={<span class="mono">{libraryId(y)}</span>}
                    note={
                      <span title={absTime(y.yanked_at)}>
                        <span class="mono" title={y.source}>
                          {versionLabel(y.source)}
                        </span>{" "}
                        · yanked {relTime(y.yanked_at)} by <span class="mono">{y.yanked_by}</span>
                      </span>
                    }
                    action={
                      <BusyButton
                        class="row-act"
                        busy={unyanking.busy(y.content_hash)}
                        busyLabel="Lifting yank…"
                        onClick={() => unyank(y.content_hash)}
                      >
                        Lift yank
                      </BusyButton>
                    }
                  >
                    {y.reason}
                  </DetailRow>
                </DetailItem>
              )}
            </For>
          </DetailRows>
        </Section>
      </Show>

      <Show when={data()}>
        <TrustedSources org={props.org} trusted={trusted()} installed={rows()} onStop={setUntrusting} />
      </Show>

      <Show when={installing()}>
        <InstallLibraryDialog org={props.org} onClose={() => setInstalling(false)} />
      </Show>
      <Show when={untrusting()}>
        {(t) => (
          <ConfirmAction
            eyebrow={`${props.org} · libraries`}
            title="Stop trusting this source?"
            purpose={<span class="mono">{t().source}</span>}
            confirmLabel="Stop trusting"
            busyLabel="Stopping trust…"
            danger
            onConfirm={async () => {
              await untrustLibrarySource(props.org, t().source, t().grant);
              setError(null);
              setNotice(`${t().source} is no longer trusted with ${grantLabel(t().grant)}.`);
              reload();
            }}
            onClose={() => setUntrusting(null)}
          >
            <p>{untrustEffect(t().grant)}</p>
          </ConfirmAction>
        )}
      </Show>
    </>
  );
}
