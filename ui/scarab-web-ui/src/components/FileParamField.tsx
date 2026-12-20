// A file input of the Run dialog. Choose file opens the browser's file
// picker; the picked file shows in a confirm card with the warning that
// anyone who can view the project's Runs can download it, and nothing is
// sent until Upload is pressed. The card then folds to one line with
// Replace. A file from an earlier run ("New run with these inputs") starts
// folded, with the run it came from; an expired one asks for the file again.
//
// The state and what each button does live in ../file-upload, which the
// no-DOM tests drive; this component draws them. The dialog passes its
// upload queue (`upload`), so its files go one at a time; closing the
// dialog stops this field's upload, or drops it from the queue.
import { createEffect, createSignal, on, onCleanup, Show } from "solid-js";
import { dayMonth, relTime } from "../fmt";
import { formatDeclaredSize, formatSize } from "../format";
import {
  busyLabel,
  cardTitle,
  expiredText,
  fileField,
  initialState,
  runLabel,
  stageOf,
  tooLarge,
  tooLargeText,
  waitText,
  type FieldState,
  type Uploader,
} from "../file-upload";
import type { FileValue, ParamSpec, PrefillFrom } from "../params";
import type { UploadOutcome } from "../api/runs";
import BusyButton from "./BusyButton";
import { Field } from "./Field";
import Icon from "./Icon";

/** The largest file an input with no `max_size` takes (10 MiB). */
const FILE_PARAM_MAX_BYTES = 10 * 1024 * 1024;

export default function FileParamField(props: {
  org: string;
  repo: string;
  spec: ParamSpec;
  value: FileValue;
  error: string | undefined;
  /** The run a reused file comes from, for its expiry. */
  from?: PrefillFrom;
  /** The dialog's upload queue. */
  upload: (file: Blob, opts: Parameters<Uploader>[1] & { maxSize?: number }) => Promise<UploadOutcome>;
  onChange: (v: FileValue) => void;
}) {
  const maxSize = () => props.spec.max_size ?? FILE_PARAM_MAX_BYTES;
  const [st, setSt] = createSignal<FieldState>(initialState(props.value));
  // A value set from outside (the form filled in, or filled in again)
  // starts the field over. Not deferred: the form's values are set by an
  // effect that can run after this component was made and before this
  // effect's first run, and a deferred effect would miss that value.
  createEffect(
    on(
      () => props.value,
      (v) => {
        if (v !== st().value) setSt(initialState(v));
      },
    ),
  );
  const field = fileField({
    get maxSize() {
      return maxSize();
    },
    upload: (file, o) => props.upload(file, { ...o, maxSize: maxSize() }),
    get: st,
    set: (s) => {
      setSt(s);
      if (s.value !== props.value) props.onChange(s.value);
    },
  });
  onCleanup(() => field.dispose());

  let input: HTMLInputElement | undefined;
  const choose = () => input?.click();
  const picked = (e: Event & { currentTarget: HTMLInputElement }) => {
    const f = e.currentTarget.files?.[0];
    // The same file can be picked again after Cancel.
    e.currentTarget.value = "";
    if (f) field.pick(f, { name: f.name, size: f.size, modified: f.lastModified });
  };

  const stage = () => stageOf(st());
  const big = () => tooLarge(st(), maxSize());
  const pct = () => {
    const p = st().picked;
    return p && p.size > 0 ? Math.min(100, Math.floor((st().sent / p.size) * 100)) : 0;
  };
  const placed = () => props.spec.path;
  const reuse = () => {
    const v = st().value;
    return v.kind === "reuse" ? v : null;
  };
  const keptLabel = () => {
    const k = st().kept;
    if (!k) return null;
    if (k.kind === "reuse") return `Keep ${k.file.filename} from ${runLabel(k.run, k.runNumber)}`;
    if (k.kind === "uploaded") return `Keep ${k.filename}`;
    return null;
  };
  const help = () => {
    const r = reuse();
    if (r?.expired) {
      return (
        <span class="fp-gone-note">
          {expiredText({
            run: r.run,
            number: r.runNumber,
            expiresAt: props.from?.expiresAt,
            retentionDays: props.from?.retentionDays,
          })}
        </span>
      );
    }
    if (r) return props.spec.description;
    return (
      <>
        {props.spec.description ? `${props.spec.description} ` : ""}
        <Show when={placed()}>
          {(p) => (
            <>
              Placed at <span class="mono">{p()}</span>.{" "}
            </>
          )}
        </Show>
        Viewers of this project's Runs can download it.
      </>
    );
  };
  const card = () => stage() === "confirm" || stage() === "uploading";

  return (
    <Field
      class={`rpd-cell${card() ? " rpd-wide" : ""}`}
      label={<span class="mono">{props.spec.name}</span>}
      required={props.spec.required}
      help={help()}
      error={props.error}
    >
      <input ref={input} type="file" class="sr-only" tabIndex={-1} aria-hidden="true" onChange={picked} />
      <Show when={stage() === "idle"}>
        <div class="fp-pick">
          <button type="button" class="btn btn-ghost btn-sm" onClick={choose}>
            <Icon icon="file" size={13} /> Choose file
          </button>
          <Show when={keptLabel()} fallback={<span class="fp-meta">up to {formatDeclaredSize(maxSize())}</span>}>
            {(k) => (
              <button type="button" class="fp-keep" onClick={() => field.keep()}>
                {k()}
              </button>
            )}
          </Show>
        </div>
      </Show>
      <Show when={card() && st().picked}>
        {(p) => (
          <div class="fp-cf" classList={{ "is-err": !!st().error || big(), "is-run": st().uploading && !st().error }}>
            <div class="fp-cf-h">
              <span class="fp-cf-step">2 of 2</span>
              <span class="fp-cf-t">{cardTitle(st(), maxSize())}</span>
            </div>
            <div class="fp-cf-b">
              <div class="fp-cf-file">
                <span class="fp-ic">
                  <Icon icon="file" size={15} />
                </span>
                <span class="fp-nm">{p().name}</span>
                <span class="fp-sub">
                  {st().uploading || st().stopped
                    ? `${formatSize(st().sent)} of ${formatSize(p().size)}`
                    : formatSize(p().size)}
                  <Show when={!st().uploading && !st().stopped && p().modified}>
                    {(m) => <> · changed {dayMonth(m())}</>}
                  </Show>
                  <Show when={placed()}>{(at) => <> · placed at {at()}</>}</Show>
                </span>
              </div>
              <Show when={st().uploading || st().stopped}>
                <div class="fp-cf-bar" classList={{ stopped: st().stopped && !st().uploading }}>
                  <i style={{ width: `${pct()}%` }} />
                </div>
              </Show>
              <Show when={waitText(st())}>
                {(w) => (
                  <p class="fp-cf-wait" role="status">
                    <Icon icon="clock" size={13} />
                    <span>{w()}</span>
                  </p>
                )}
              </Show>
              <Show when={!st().error && !big()}>
                <div class="fp-cf-warn">
                  <Icon icon="eye" size={14} />
                  <span>
                    Anyone who can view this project's Runs will be able to download {p().name}. Put secrets in
                    Secrets.
                  </span>
                </div>
              </Show>
              <Show when={big() ? tooLargeText(maxSize()) : st().error}>
                {(e) => (
                  <p class="fp-cf-err" role="alert">
                    <Icon icon="circle-alert" size={13} />
                    <span>{e()}</span>
                  </p>
                )}
              </Show>
            </div>
            <div class="fp-cf-f">
              <Show when={!st().uploading}>
                <button type="button" class="btn btn-ghost btn-sm" onClick={choose}>
                  Choose another
                </button>
              </Show>
              <span class="sp" />
              <button type="button" class="btn btn-ghost btn-sm" onClick={() => field.cancel()}>
                Cancel
              </button>
              <BusyButton
                type="button"
                class="btn btn-primary btn-sm"
                busy={st().uploading}
                busyLabel={busyLabel(st(), pct())}
                disabled={big()}
                onClick={() => void field.upload()}
              >
                <Show when={st().error} fallback={<><Icon icon="upload" size={13} /> Upload</>}>
                  <Icon icon="rotate-ccw" size={13} /> Try again
                </Show>
              </BusyButton>
            </div>
          </div>
        )}
      </Show>
      <Show when={stage() === "uploaded" && st().value.kind === "uploaded" && st().value}>
        {(v) => {
          const u = v() as Extract<FileValue, { kind: "uploaded" }>;
          return (
            <div class="fp-done">
              <span class="fp-ic">
                <Icon icon="check" size={15} />
              </span>
              <span class="fp-tx">
                <span class="fp-nm">{u.filename}</span>
                <span class="fp-sub">
                  {formatSize(u.size)} · sha256 {u.sha256.slice(0, 8)}
                </span>
              </span>
              <button type="button" class="btn btn-ghost btn-sm" onClick={() => field.replace()}>
                Replace
              </button>
            </div>
          );
        }}
      </Show>
      <Show when={(stage() === "reuse" || stage() === "expired") && reuse()}>
        {(r) => (
          <div class="fp-done" classList={{ "is-gone": r().expired }}>
            <span class="fp-ic" classList={{ hist: !r().expired, warn: r().expired }}>
              <Icon icon={r().expired ? "file-x" : "history"} size={15} />
            </span>
            <span class="fp-tx">
              <span class="fp-nm">{r().file.filename}</span>
              <span class="fp-sub">
                {formatSize(r().file.size)} · from{" "}
                <a href={`/${props.org}/${props.repo}/runs/${r().run}`}>{runLabel(r().run, r().runNumber)}</a>
                <Show when={r().expired && r().file.uploader}>{(u) => <> · uploaded by {u()}</>}</Show>
              </span>
              <Show when={!r().expired && r().file.uploader}>
                {(u) => (
                  <span class="fp-sub">
                    uploaded by {u()}
                    <Show when={r().file.uploaded_at}>{(at) => <> · {relTime(at())}</>}</Show>
                  </span>
                )}
              </Show>
            </span>
            <Show
              when={r().expired}
              fallback={
                <button type="button" class="btn btn-ghost btn-sm" onClick={() => field.replace()}>
                  Replace
                </button>
              }
            >
              <button type="button" class="btn btn-ghost btn-sm" onClick={choose}>
                <Icon icon="file" size={13} /> Choose file
              </button>
            </Show>
          </div>
        )}
      </Show>
    </Field>
  );
}
