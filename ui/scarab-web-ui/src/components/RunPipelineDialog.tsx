// The run form for one pipeline at one commit, as a dialog. The launcher opens
// it when you pick a pipeline; a run's page opens it filled in with that run's
// inputs ("New run with these inputs").
//
// The interface is read at a ref (the launcher passes the commit its catalog
// resolved; a run's page passes the run's branch, so the new run takes the
// branch's latest commit). The dispatch names the branch or tag the form was
// read at, with the commit it resolved to (dispatch-request.ts): the run
// records the branch and pins to that commit, so the form and the run see the
// same config. When the branch has moved since, the server refuses (409) and
// the form can be read again at the branch. Client checks are
// static only (required, type, options); the pipeline's `validate:` rules run
// on the server at dispatch and come back as a field error.
//
// A file input uploads its file before the run starts (FileParamField); the
// Run button waits until every file input has one. Opened from a run's page,
// a file input starts with that run's file, sent as a reference to it. A
// secret input (SecretInput) always starts empty: no run gives its value back.
//
// The dispatch carries an idempotency key, the same for the same form. When no
// answer came, Run sends the request again: the server then answers with the
// run the first one started, and the dialog opens it.
//
// Layout: required inputs first, then the optional ones, both in a two-column
// grid so short controls sit side by side; on/off inputs gather at the end of
// their section. The reason is not a pipeline input, so it sits last, apart.
import { createEffect, createResource, createSignal, For, Show } from "solid-js";
import { useNavigate } from "@solidjs/router";
import {
  aboutServer,
  pipelineInterface,
  dispatchRun,
  listRefs,
  uploadFile,
  PipelineCompileError,
  DISPATCH_REF_MOVED,
} from "../api/client";
import { uploadQueue } from "../file-upload";
import {
  canRunForm,
  fileFooterNote,
  formValuesToKeep,
  initialValues,
  isFileValue,
  isSecretFile,
  reconcilePrefill,
  secretGoesTo,
  validateField,
  validateForm,
  toRequestParams,
  mapServerError,
  type FieldValue,
  type ParamSpec,
  type PrefillFrom,
  type SecretStep,
} from "../params";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import CompileErrors from "./CompileErrors";
import { Checkbox, Field, Input, Textarea } from "./Field";
import SearchSelect from "./SearchSelect";
import Icon from "./Icon";
import BusyButton from "./BusyButton";
import FileParamField from "./FileParamField";
import SecretFileInput from "./SecretFileInput";
import SecretInput from "./SecretInput";
import { dispatchRequest, startsAtCommit, type FormRef } from "../dispatch-request";
import { requestKeys } from "../request-keys";

/** A choice shows as one row of buttons when its options are few and short
 * (this many characters in all); otherwise as a dropdown. */
const SEGMENTED_CHARS = 32;
const segmented = (options: string[]) =>
  options.length > 0 && options.length <= 4 && options.join("").length <= SEGMENTED_CHARS;

/** Where a filled-in form starts, in words: a tag names one commit, a branch
 * its latest. */
function startsAt(ref: string): string {
  return ref.startsWith("refs/tags/") ? `at tag ${ref.slice("refs/tags/".length)}` : `at the latest commit on ${ref}`;
}

export default function RunPipelineDialog(props: {
  org: string;
  repo: string;
  /** The pipeline as the server finds it: a file name or a `.scarab/` path. */
  pipeline: string;
  /** The name the header shows, when it is not `pipeline`: a run's pipeline
   * name, which is the file's `name:` when it has one. */
  label?: string;
  /** The ref the form is read at: a branch, a tag or a commit. The run pins
   * to the commit the server resolves it to. */
  gitRef: string;
  /** What the ref was picked as (a branch, a tag), for the header. */
  refName?: string | null;
  /** The branch or tag the run should record (or the commit, when the form
   * was read at one): what the dispatch names. */
  at: FormRef;
  /** `gitRef` is a branch that may since have been deleted (a branch is
   * often deleted when its pull request merges): check that it exists, and
   * read the default branch instead when it does not. */
  branchMayBeGone?: boolean;
  /** A prior run's inputs: the form starts from them, not the defaults. An
   * input whose value no longer passes starts from its default. */
  prefill?: Record<string, unknown>;
  /** The run `prefill` was read from, and its files: a file input starts
   * with that run's file. */
  prefillFrom?: PrefillFrom;
  onClose: () => void;
}) {
  const nav = useNavigate();
  // The dialog's uploads go one at a time, across its file inputs: the
  // server takes one upload per person at once.
  const upload = uploadQueue((file, o) => uploadFile(props.org, props.repo, file, o));
  // The ref the form reads. A branch that no longer exists is replaced by the
  // default branch, and `gone` names it for the notice. When the refs call
  // fails, the branch is tried as given and `unchecked` says why it was not
  // checked.
  type Target = { ref: string; name: string | null; gone: string | null; unchecked?: string };
  const [target] = createResource(
    () => ({ ref: props.gitRef, name: props.refName ?? null, check: !!props.branchMayBeGone }),
    async (k): Promise<Target> => {
      if (!k.check) return { ref: k.ref, name: k.name, gone: null };
      let r;
      try {
        r = await listRefs(props.org, props.repo, k.ref);
      } catch (e) {
        const why = e instanceof Error ? e.message : String(e);
        return { ref: k.ref, name: k.name, gone: null, unchecked: why };
      }
      const exists = r.refs.some((x) => x.kind === "branch" && x.name === k.ref);
      if (exists || !r.defaultBranch) return { ref: k.ref, name: k.name, gone: null };
      return { ref: r.defaultBranch, name: r.defaultBranch, gone: k.ref };
    },
  );
  // What the dispatch names: the default branch when the run's branch is gone.
  const at = (): FormRef => {
    const t = target();
    return t?.gone ? { kind: "branch", name: t.ref } : props.at;
  };
  // Set when the server said the ref moved since the form was read: the form
  // is read again at the ref the dispatch names, keeping the inputs filled in.
  const [reread, setReread] = createSignal<{ ref: string; values: Record<string, unknown> } | null>(null);
  const [iface] = createResource(
    () => {
      const t = target();
      return t ? { name: props.pipeline, ref: reread()?.ref ?? t.ref } : null;
    },
    (k) => pipelineInterface(props.org, props.repo, k.name, k.ref),
  );
  // Reading an errored resource throws; every read goes through this guard.
  const ifaceValue = () => (iface.error ? undefined : iface());

  const [values, setValues] = createSignal<Record<string, FieldValue>>({});
  const [fieldErrors, setFieldErrors] = createSignal<Record<string, string>>({});
  const [formError, setFormError] = createSignal<string | null>(null);
  // The dispatch named a ref that moved since the form was read (409).
  const [moved, setMoved] = createSignal<string | null>(null);
  const [dropped, setDropped] = createSignal<string[]>([]);
  const [reset, setReset] = createSignal<string[]>([]);
  const [notCarried, setNotCarried] = createSignal<string[]>([]);
  const [submitting, setSubmitting] = createSignal(false);
  const keyOf = requestKeys();
  // Whether the server starts one run for a key. Read when the dialog opens,
  // because it is needed when the server cannot be reached.
  const [oneRun] = createResource(() =>
    aboutServer().then(
      (a) => a.idempotent_starts === true,
      () => false,
    ),
  );
  const [reason, setReason] = createSignal("");

  // Start from the prior run's inputs when given (leaving out ones the
  // pipeline no longer declares, and starting ones whose value no longer
  // passes from their default), else from the declared defaults.
  createEffect(() => {
    const i = ifaceValue();
    if (!i) return;
    const prior = reread()?.values ?? props.prefill;
    if (prior) {
      const r = reconcilePrefill(i.inputs, prior, props.prefillFrom);
      setValues(r.values);
      setDropped(r.dropped);
      setReset(r.reset);
      setNotCarried(r.notCarried);
    } else {
      setValues(initialValues(i.inputs));
      setDropped([]);
      setReset([]);
      setNotCarried([]);
    }
    setFieldErrors({});
    setFormError(null);
    setMoved(null);
  });

  const setField = (name: string, v: FieldValue) => {
    setValues((prev) => ({ ...prev, [name]: v }));
    setFieldErrors((prev) => {
      const next = { ...prev };
      delete next[name];
      return next;
    });
  };

  const required = () => (ifaceValue()?.inputs ?? []).filter((s) => s.required);
  const optional = () => (ifaceValue()?.inputs ?? []).filter((s) => !s.required);
  // A file input with no file yet, or one still uploading, holds the run back.
  const fileNote = () => fileFooterNote(ifaceValue()?.inputs ?? [], values());
  const canRun = () => canRunForm(ifaceValue()) && !fileNote();

  async function submit() {
    const i = ifaceValue();
    if (!i) return;
    const errs = validateForm(i.inputs, values());
    if (Object.keys(errs).length > 0) {
      setFieldErrors(errs);
      return;
    }
    setSubmitting(true);
    setFormError(null);
    try {
      const body = dispatchRequest(at(), {
        sha: i.sha,
        pipeline: props.pipeline,
        params: toRequestParams(i.inputs, values()),
        reason: reason(),
      });
      const res = await dispatchRun(props.org, props.repo, body, { key: keyOf(body), oneRun: oneRun.latest === true });
      if (res.ok) {
        props.onClose();
        nav(`/${props.org}/${props.repo}/runs/${res.id}`);
        return;
      }
      // No answer came: the run may exist, and the message says what to do.
      if (res.unreached) {
        setFormError(res.message);
        return;
      }
      // The branch moved since the form was read: the server's words, and a
      // way to read the form again at the branch.
      if (res.code === DISPATCH_REF_MOVED) {
        setFormError(res.message);
        setMoved(body.ref);
        return;
      }
      const mapped = mapServerError(res.message, i.inputs.map((s) => s.name));
      setFieldErrors(mapped.fieldErrors);
      setFormError(mapped.formError ?? (Object.keys(mapped.fieldErrors).length > 0 ? "Fix the marked inputs." : null));
    } finally {
      setSubmitting(false);
    }
  }

  // The branch or tag, then the commit it resolved to once the server says.
  const where = () => {
    const ref = target()?.ref ?? props.gitRef;
    const name = target() ? target()!.name : (props.refName ?? null);
    const label = name ?? (/^[0-9a-f]{40}$/.test(ref) ? null : ref);
    const sha = ifaceValue()?.sha.slice(0, 7) ?? (label ? null : ref.slice(0, 7));
    return [label, sha].filter(Boolean).join(" · ");
  };
  // The launcher, for picking another ref when this one cannot be read.
  const launcher = `/${props.org}/${props.repo}/run`;

  const Grid = (p: { specs: ParamSpec[] }) => {
    const field = (spec: ParamSpec) => (
      <ParamField
        spec={spec}
        value={values()[spec.name]}
        error={fieldErrors()[spec.name]}
        onChange={(v) => setField(spec.name, v)}
        org={props.org}
        repo={props.repo}
        from={props.prefillFrom}
        upload={upload}
        goesTo={ifaceValue()?.secret_steps?.[spec.name]}
        sending={submitting()}
      />
    );
    // On/off inputs read as a group on their own rows after the others.
    const fields = () => p.specs.filter((s) => s.type !== "boolean");
    const switches = () => p.specs.filter((s) => s.type === "boolean");
    return (
      <>
        <Show when={fields().length > 0}>
          <div class="rpd-grid">
            <For each={fields()}>{field}</For>
          </div>
        </Show>
        <Show when={switches().length > 0}>
          <div class="rpd-grid">
            <For each={switches()}>{field}</For>
          </div>
        </Show>
      </>
    );
  };

  return (
    <Modal
      size="wide"
      icon="play"
      eyebrow={`${props.org}/${props.repo} · ${where()}`}
      title={`Run ${props.label ?? props.pipeline}`}
      purpose={
        props.prefill
          ? `Filled in with the inputs of ${
              props.prefillFrom?.number !== undefined ? `Run #${props.prefillFrom.number}` : "the run you came from"
            }${
              target()?.name ? `, ${startsAt(target()!.name!)}` : ""
            }.`
          : undefined
      }
      busy={submitting()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={formError()}>{(e) => <ModalMessage>{e()}</ModalMessage>}</Show>
          <Show when={!formError() && fileNote()}>
            {(n) => {
              const note = n();
              return note.kind === "waiting" ? (
                <span class="rpd-file-note">
                  <span class="btn-spin" aria-hidden="true" /> Waiting for {note.filename} to finish uploading.
                </span>
              ) : (
                <span class="rpd-file-note">
                  Upload <span class="mono">{note.names.join(", ")}</span> to start the run.
                </span>
              );
            }}
          </Show>
          <span class="sp" />
          <Show when={moved()}>
            {(ref) => (
              <button
                type="button"
                class="btn btn-ghost"
                disabled={submitting()}
                onClick={() => {
                  const i = ifaceValue();
                  setReread({ ref: ref(), values: i ? formValuesToKeep(i.inputs, values()) : {} });
                }}
              >
                Read the form again
              </button>
            )}
          </Show>
          <button type="button" class="btn btn-ghost" onClick={props.onClose} disabled={submitting()}>
            Cancel
          </button>
          <BusyButton
            type="button"
            class="btn btn-primary"
            busy={submitting()}
            busyLabel="Starting…"
            onClick={() => void submit()}
            disabled={!canRun()}
          >
            <Icon icon="play" size={14} /> Run
          </BusyButton>
        </>
      }
    >
      <Show when={target()?.unchecked}>
        {(why) => (
          <p class="rpd-notice">
            <Icon icon="info" size={13} />
            <span>Could not check that the branch <span class="mono">{props.gitRef}</span> still
            exists ({why()}), so this form reads it as given.</span>
          </p>
        )}
      </Show>
      <Show when={startsAtCommit(at(), ifaceValue()?.sha)}>
        <p class="rpd-notice">
          <Icon icon="info" size={13} />
          <span>This run starts at a commit, not at a branch or tag, so it is treated as code
          from a fork: its steps get none of their secrets or cloud identities, and an
          Environment that limits refs refuses it. To run with them,{" "}
          <a href={launcher} onClick={() => props.onClose()}>
            start it from a branch or tag
          </a>
          .</span>
        </p>
      </Show>
      <Show when={target()?.gone}>
        {(g) => (
          <p class="rpd-notice">
            <Icon icon="info" size={13} />
            <span>The branch <span class="mono">{g()}</span> no longer exists, so this form
            reads the pipeline at <span class="mono">{target()!.ref}</span>, the default branch.</span>
          </p>
        )}
      </Show>
      <Show when={!target.loading && !iface.loading} fallback={<p class="empty">Reading the pipeline's inputs…</p>}>
        <Show
          when={!iface.error}
          fallback={
            iface.error instanceof PipelineCompileError ? (
              <CompileErrors errors={iface.error.failure.errors} refName={props.refName ?? undefined} sha={iface.error.failure.sha} />
            ) : (
              <div class="rpd-fail">
                <p class="error">{(iface.error as Error)?.message ?? "Could not read the pipeline's inputs."}</p>
                <p class="dlg-ctx">
                  <a href={launcher} onClick={() => props.onClose()}>
                    Open Run pipeline
                  </a>{" "}
                  to pick another branch, tag or commit.
                </p>
              </div>
            )
          }
        >
          <Show when={ifaceValue()}>
            {(i) => (
              <Show
                when={i().manual}
                fallback={
                  <p class="dlg-ctx">
                    This pipeline does not declare <code>on: manual</code> at {where()}, so it cannot be started from
                    here.
                  </p>
                }
              >
                <Show when={dropped().length > 0}>
                  <p class="rpd-notice">
                    <Icon icon="info" size={13} />
                    <span>Left out {dropped().length === 1 ? "an input" : "inputs"} the pipeline
                    no longer declares: <span class="mono">{dropped().join(", ")}</span></span>
                  </p>
                </Show>
                <Show when={reset().length > 0}>
                  <p class="rpd-notice">
                    <Icon icon="info" size={13} />
                    <span>Started from the default, as the earlier value no longer passes:{" "}
                    <span class="mono">{reset().join(", ")}</span></span>
                  </p>
                </Show>
                <Show when={notCarried().length > 0}>
                  <p class="rpd-notice">
                    <Icon icon="info" size={13} />
                    <span>{notCarried().length === 1 ? "A file input is" : "File inputs are"} not
                    carried over from the earlier run:{" "}
                    <span class="mono">{notCarried().join(", ")}</span></span>
                  </p>
                </Show>
                <Show when={required().length > 0}>
                  <ModalSection title="Required">
                    <Grid specs={required()} />
                  </ModalSection>
                </Show>
                <Show when={optional().length > 0}>
                  <ModalSection title="Optional">
                    <Grid specs={optional()} />
                  </ModalSection>
                </Show>
                <Show when={i().inputs.length === 0}>
                  <p class="rpd-none">This pipeline takes no inputs.</p>
                </Show>
                <ModalSection
                  title="Reason"
                >
                  <Field
                    label="Why this run"
                    help="Shown as the run's title. Optional, unless the pipeline's Environment requires a reason."
                  >
                    <Input value={reason()} onValue={setReason} placeholder="e.g. Re-run after fixing the registry login" />
                  </Field>
                </ModalSection>
              </Show>
            )}
          </Show>
        </Show>
      </Show>
    </Modal>
  );
}

// ---- one control per input type --------------------------------------------

function ParamField(props: {
  spec: ParamSpec;
  value: FieldValue | undefined;
  error: string | undefined;
  onChange: (v: FieldValue) => void;
  org: string;
  repo: string;
  from: PrefillFrom | undefined;
  upload: ReturnType<typeof uploadQueue>;
  /** For a secret input: the steps that get it. */
  goesTo: SecretStep[] | undefined;
  sending: boolean;
}) {
  const spec = props.spec;
  const str = () => (typeof props.value === "string" ? props.value : "");
  const label = <span class="mono">{spec.name}</span>;

  if (spec.type === "boolean") {
    return (
      <div class="rpd-cell rpd-bool">
        <Checkbox checked={props.value === true} onChecked={(v) => props.onChange(v)} label={label} help={spec.description} />
      </div>
    );
  }

  if (spec.secret && spec.type === "file") {
    return (
      <Field
        class="rpd-cell"
        label={label}
        required={spec.required}
        help={`${spec.description ? `${spec.description} ` : ""}${secretGoesTo(props.goesTo)}`}
        error={props.error}
      >
        <SecretFileInput
          value={isSecretFile(props.value) ? props.value : null}
          onValue={(v) => props.onChange(v)}
          disabled={props.sending}
        />
      </Field>
    );
  }

  if (spec.type === "file") {
    return (
      <FileParamField
        org={props.org}
        repo={props.repo}
        spec={spec}
        value={isFileValue(props.value) ? props.value : { kind: "none" }}
        error={props.error}
        from={props.from}
        upload={props.upload}
        onChange={(v) => props.onChange(v)}
      />
    );
  }

  if (spec.secret || (spec.type === "string" && spec.format === "json")) {
    // Whether the text is JSON is said once the box is left, not while it is
    // typed.
    const [left, setLeft] = createSignal(false);
    const problem = () => props.error ?? (left() && str() !== "" ? validateField(spec, str()) : null);
    const set = (v: string) => {
      setLeft(false);
      props.onChange(v);
    };
    const help = () => (
      <>
        {spec.description}
        <Show when={spec.format === "json"}> Must be valid JSON.</Show>
        <Show when={spec.secret}> {secretGoesTo(props.goesTo)}</Show>
      </>
    );
    return (
      <div class="rpd-wide" onFocusOut={() => setLeft(true)}>
        <Field label={label} required={spec.required} help={help()} error={problem()}>
          <Show when={spec.secret} fallback={<Textarea mono rows={4} value={str()} onValue={set} />}>
            <SecretInput value={str()} onValue={set} disabled={props.sending} />
          </Show>
        </Field>
      </div>
    );
  }

  const options = spec.options ?? [];
  return (
    <Field class="rpd-cell" label={label} required={spec.required} help={spec.description} error={props.error}>
      <Show when={spec.type === "choice" && segmented(options)}>
        <div class="rpd-seg" role="radiogroup" aria-label={spec.name}>
          <For each={options}>
            {(o) => (
              <button
                type="button"
                role="radio"
                aria-checked={str() === o}
                class="rpd-seg-opt mono"
                classList={{ on: str() === o }}
                onClick={() => props.onChange(o)}
              >
                {o}
              </button>
            )}
          </For>
        </div>
      </Show>
      <Show when={spec.type === "choice" && !segmented(options)}>
        <SearchSelect
          class="ss-block"
          placeholder="Select…"
          searchPlaceholder="Search options…"
          value={str()}
          onChange={(v) => props.onChange(v)}
          options={options.map((o) => ({ value: o, label: o }))}
        />
      </Show>
      <Show when={spec.type === "number"}>
        <Input
          mono
          inputmode="decimal"
          value={str()}
          onValue={(v) => props.onChange(v)}
          placeholder={spec.required ? "" : String(spec.default ?? "")}
        />
      </Show>
      <Show when={spec.type === "string"}>
        {/* An emptied optional string is sent empty, not as its default. */}
        <Input value={str()} onValue={(v) => props.onChange(v)} />
      </Show>
    </Field>
  );
}
