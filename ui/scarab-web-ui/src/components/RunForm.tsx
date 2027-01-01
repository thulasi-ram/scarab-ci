// The run form for one pipeline at one commit: its state, its request, and the
// pieces that draw it. The Run pipeline page shows it in its right column; a
// run's page shows it in a dialog, filled in with that run's inputs
// (RunPipelineDialog, "New run with these inputs").
//
// The interface is read at a ref (the page passes the commit its catalog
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
// run the first one started, and the form opens it.
import { createEffect, createResource, createSignal, For, on, Show, type JSX } from "solid-js";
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
  withoutSecrets,
} from "../params";
import CompileErrors from "./CompileErrors";
import { Field, Input, Switch, Textarea } from "./Field";
import SearchSelect from "./SearchSelect";
import Icon from "./Icon";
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

/** The inputs a form holds that were typed or filled in, and its reason.
 * `secrets` names the secret ones, whose values are not in here. */
export type Typed = { values: Record<string, unknown>; secrets: string[]; reason: string };

export type RunFormProps = {
  org: string;
  repo: string;
  /** The pipeline as the server finds it: a file name or a `.scarab/` path. */
  pipeline: string;
  /** The ref the form is read at: a branch, a tag or a commit. The run pins
   * to the commit the server resolves it to. When it changes, the form is read
   * again and keeps what was typed. */
  gitRef: string;
  /** What the ref was picked as (a branch, a tag), for the texts. */
  refName?: string | null;
  /** The branch or tag the run should record (or the commit, when the form
   * was read at one): what the dispatch names. */
  at: FormRef;
  /** `gitRef` is a branch that may since have been deleted (a branch is
   * often deleted when its pull request merges): check that it exists, and
   * read the default branch instead when it does not. */
  branchMayBeGone?: boolean;
  /** Inputs to start from, not the defaults: a prior run's, or what this form
   * held when it was last shown. An input whose value no longer passes starts
   * from its default. */
  prefill?: Record<string, unknown>;
  /** The run `prefill` was read from, and its files: a file input starts
   * with that run's file. */
  prefillFrom?: PrefillFrom;
  /** The secrets this form held when it was last shown: to type again. */
  secretsToRetype?: string[];
  /** The reason to start from. */
  reason?: string;
  /** The run started; its page opens next. */
  onStarted?: () => void;
};

export type RunForm = ReturnType<typeof createRunForm>;

export function createRunForm(props: RunFormProps) {
  const nav = useNavigate();
  // The form's uploads go one at a time, across its file inputs: the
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
  // is read again at the ref the dispatch names. An object, so that a second
  // move of the same ref reads it again too.
  const [reread, setReread] = createSignal<{ ref: string } | null>(null);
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
  // Whether the server starts one run for a key. Read when the form opens,
  // because it is needed when the server cannot be reached.
  const [oneRun] = createResource(() =>
    aboutServer().then(
      (a) => a.idempotent_starts === true,
      () => false,
    ),
  );
  const [reason, setReason] = createSignal(props.reason ?? "");
  // Run was pressed with no reason, and the Environment asks for one.
  const [reasonMissing, setReasonMissing] = createSignal(false);

  // What the form starts from, when not the declared defaults, and the run its
  // files come from.
  type Start = { values: Record<string, unknown>; from?: PrefillFrom; secrets?: string[] };
  const [start, setStart] = createSignal<Start | null>(
    props.prefill ? { values: props.prefill, from: props.prefillFrom, secrets: props.secretsToRetype } : null,
  );
  // The inputs typed or filled in since the form opened: what it keeps when
  // the ref changes. The others take the new ref's defaults.
  const touched = new Set<string>();

  // Leaves out inputs the pipeline does not declare, and starts ones whose
  // value does not pass from their default.
  createEffect(() => {
    const i = ifaceValue();
    if (!i) return;
    const prior = start();
    touched.clear();
    if (prior) {
      const r = reconcilePrefill(i.inputs, prior.values, prior.from);
      const atDefault = new Set([...r.dropped, ...r.reset, ...r.notCarried]);
      for (const name of Object.keys(prior.values)) if (!atDefault.has(name)) touched.add(name);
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
    touched.add(name);
    setValues((prev) => ({ ...prev, [name]: v }));
    setFieldErrors((prev) => {
      const next = { ...prev };
      delete next[name];
      return next;
    });
  };

  /** What was typed or filled in, to start this pipeline's next form from. */
  const typed = (): Typed => {
    const i = ifaceValue();
    // The form could not be read at this ref: what it would have started from.
    if (!i) {
      const left = withoutSecrets(start()?.values ?? {});
      return { ...left, secrets: [...(start()?.secrets ?? []), ...left.secrets], reason: reason() };
    }
    const all = formValuesToKeep(i.inputs, values());
    const left = withoutSecrets(Object.fromEntries(Object.entries(all).filter(([k]) => touched.has(k))));
    return { ...left, secrets: [...toRetype(), ...left.secrets], reason: reason() };
  };
  /** The secrets typed for another pipeline, branch or commit, and not typed
   * again yet. */
  const toRetype = () => {
    const asked = new Set((ifaceValue()?.inputs ?? []).filter((s) => s.secret).map((s) => s.name));
    return (start()?.secrets ?? []).filter((name) => asked.has(name) && !values()[name]);
  };
  createEffect(
    on(
      () => props.gitRef,
      () => {
        const { values, secrets } = typed();
        setStart({ values, secrets, from: start()?.from });
        setReread(null);
      },
      { defer: true },
    ),
  );

  /** Puts the focus on the first marked input. */
  const focusError = () =>
    queueMicrotask(() =>
      document
        .querySelector(":is(.rpd-cell, .rpd-wide, .rpd-reason) .f-err")
        ?.closest(".f")
        ?.querySelector<HTMLElement>("input, textarea, button")
        ?.focus(),
    );

  const required = () => (ifaceValue()?.inputs ?? []).filter((s) => s.required);
  const optional = () => (ifaceValue()?.inputs ?? []).filter((s) => !s.required);
  // A file input with no file yet, or one still uploading, holds the run back.
  const fileNote = () => fileFooterNote(ifaceValue()?.inputs ?? [], values());
  const loading = () => target.loading || iface.loading;
  const canRun = () => !loading() && canRunForm(ifaceValue()) && !fileNote();

  async function submit() {
    const i = ifaceValue();
    if (!i || !canRun() || submitting()) return;
    const errs = validateForm(i.inputs, values());
    setReasonMissing(!!i.environment?.reason_required && !reason().trim());
    if (Object.keys(errs).length > 0 || reasonMissing()) {
      setFieldErrors(errs);
      focusError();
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
        props.onStarted?.();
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

  return {
    props,
    upload,
    target,
    iface,
    ifaceValue,
    loading,
    at,
    values,
    setField,
    fieldErrors,
    formError,
    moved,
    dropped,
    reset,
    notCarried,
    toRetype,
    submitting,
    reason,
    setReason: (v: string) => {
      setReason(v);
      setReasonMissing(false);
    },
    reasonMissing,
    required,
    optional,
    fileNote,
    canRun,
    submit,
    where,
    typed,
    /** Files come from this run. */
    from: () => start()?.from,
    /** Fills the form in with a run's inputs. */
    fillFrom: (params: Record<string, unknown>, from: PrefillFrom) => setStart({ values: params, from }),
    /** Reads the form again at the branch that moved, with its inputs. */
    readAgain: () => {
      const ref = moved();
      const i = ifaceValue();
      if (!ref) return;
      // The new commit may send a secret to other steps.
      const left = withoutSecrets(i ? formValuesToKeep(i.inputs, values()) : {});
      setStart({ values: left.values, secrets: [...toRetype(), ...left.secrets], from: start()?.from });
      setReread({ ref });
    },
  };
}

/** Why this run: not an input of the pipeline, so it comes last. */
export function ReasonField(p: { form: RunForm; label: string; help?: string; placeholder: string }) {
  return (
    <Field
      class="rpd-reason"
      label={p.label}
      help={p.help}
      required={p.form.ifaceValue()?.environment?.reason_required}
      error={p.form.reasonMissing() ? "This pipeline's Environment needs a reason." : null}
    >
      <Input value={p.form.reason()} onValue={p.form.setReason} placeholder={p.placeholder} />
    </Field>
  );
}

const Notice = (p: { children: JSX.Element }) => (
  <p class="rpd-notice">
    <Icon icon="info" size={13} />
    <span>{p.children}</span>
  </p>
);

/** What the viewer should know of where this run starts. `pickAnother` says
 * how to start it from a branch or tag. */
export function RunFormNotices(p: { form: RunForm; pickAnother: JSX.Element }) {
  const f = p.form;
  return (
    <>
      <Show when={f.target()?.unchecked}>
        {(why) => (
          <Notice>
            Could not check that the branch <span class="mono">{f.props.gitRef}</span> still
            exists ({why()}), so this form reads it as given.
          </Notice>
        )}
      </Show>
      <Show when={startsAtCommit(f.at(), f.ifaceValue()?.sha)}>
        <Notice>
          This run starts at a commit, not at a branch or tag, so it is treated as code
          from a fork: its steps get none of their secrets or cloud identities, and an
          Environment that limits refs refuses it. To run with them, {p.pickAnother}.
        </Notice>
      </Show>
      <Show when={f.ifaceValue()?.refused}>
        {(why) => <Notice>Scarab would refuse this run: {why()}</Notice>}
      </Show>
      <Show when={f.target()?.gone}>
        {(g) => (
          <Notice>
            The branch <span class="mono">{g()}</span> no longer exists, so this form
            reads the pipeline at <span class="mono">{f.target()!.ref}</span>, the default branch.
          </Notice>
        )}
      </Show>
    </>
  );
}

/** What the form did not take from the inputs it was filled in with. */
export function CarriedNotices(p: { form: RunForm }) {
  const f = p.form;
  return (
    <>
      <Show when={f.dropped().length > 0}>
        <Notice>
          Left out {f.dropped().length === 1 ? "an input" : "inputs"} the pipeline
          no longer declares: <span class="mono">{f.dropped().join(", ")}</span>
        </Notice>
      </Show>
      <Show when={f.reset().length > 0}>
        <Notice>
          Started from the default, as the earlier value no longer passes:{" "}
          <span class="mono">{f.reset().join(", ")}</span>
        </Notice>
      </Show>
      <Show when={f.toRetype().length > 0}>
        <Notice>
          Type <span class="mono">{f.toRetype().join(", ")}</span> again. A secret is not kept for
          another pipeline, branch or commit.
        </Notice>
      </Show>
      <Show when={f.notCarried().length > 0}>
        <Notice>
          {f.notCarried().length === 1 ? "A file input is" : "File inputs are"} not
          carried over from the earlier run:{" "}
          <span class="mono">{f.notCarried().join(", ")}</span>
        </Notice>
      </Show>
    </>
  );
}

/** The form once it is read: `children`, or why there is none. `otherRef`
 * says how to read it at another ref. */
export function RunFormBody(p: { form: RunForm; otherRef: JSX.Element; children: JSX.Element }) {
  const f = p.form;
  return (
    <Show when={!f.loading()} fallback={<p class="empty">Reading the pipeline's inputs…</p>}>
      <Show
        when={!f.iface.error}
        fallback={
          f.iface.error instanceof PipelineCompileError ? (
            <CompileErrors
              errors={f.iface.error.failure.errors}
              refName={f.props.refName ?? undefined}
              sha={f.iface.error.failure.sha}
            />
          ) : (
            <div class="rpd-fail">
              <p class="error">{(f.iface.error as Error)?.message ?? "Could not read the pipeline's inputs."}</p>
              <p class="dlg-ctx">{p.otherRef}</p>
            </div>
          )
        }
      >
        <Show when={f.ifaceValue()}>
          {(i) => (
            <Show
              when={i().manual}
              fallback={
                <p class="dlg-ctx">
                  This pipeline does not declare <code>on: manual</code> at {f.where()}, so it cannot be started from
                  here.
                </p>
              }
            >
              {p.children}
            </Show>
          )}
        </Show>
      </Show>
    </Show>
  );
}

/** What holds the run back, for beside the Run button: the last refusal, or
 * the file input it waits for. `error` draws the refusal. */
export function RunFormStatus(p: { form: RunForm; error: (text: string) => JSX.Element }) {
  const f = p.form;
  return (
    <>
      <Show when={f.formError()}>{(e) => p.error(e())}</Show>
      <Show when={!f.formError() && f.fileNote()}>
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
    </>
  );
}

/** After the branch moved under the form: read it again. */
export function ReadAgain(p: { form: RunForm }) {
  return (
    <Show when={p.form.moved()}>
      <button type="button" class="btn btn-ghost" disabled={p.form.submitting()} onClick={() => p.form.readAgain()}>
        Read the form again
      </button>
    </Show>
  );
}

// ---- one control per input type --------------------------------------------

/** An input of the form, by its type. */
export function RunInput(p: { form: RunForm; spec: ParamSpec }) {
  const f = p.form;
  const spec = p.spec;
  const value = () => f.values()[spec.name];
  const str = () => {
    const v = value();
    return typeof v === "string" ? v : "";
  };
  const change = (v: FieldValue) => f.setField(spec.name, v);
  const error = () => {
    const e = f.fieldErrors()[spec.name];
    // The error takes the description's place, and an empty input is when it
    // is needed most.
    return e === "required" ? ["Needed to start the run.", spec.description].filter(Boolean).join(" ") : e;
  };
  /** For a secret input: the steps that get it. */
  const goesTo = () => secretGoesTo(f.ifaceValue()?.secret_steps?.[spec.name]);
  const label = spec.name;

  if (spec.type === "boolean") {
    return (
      <div class="rpd-cell rpd-bool">
        <Switch checked={value() === true} onChecked={change} label={label} help={spec.description} />
      </div>
    );
  }

  if (spec.secret && spec.type === "file") {
    const secretFile = () => {
      const v = value();
      return isSecretFile(v) ? v : null;
    };
    return (
      <Field
        class="rpd-cell"
        label={label}
        required={spec.required}
        help={`${spec.description ? `${spec.description} ` : ""}${goesTo()}`}
        error={error()}
      >
        <SecretFileInput
          value={secretFile()}
          onValue={change}
          disabled={f.submitting()}
        />
      </Field>
    );
  }

  if (spec.type === "file") {
    const file = () => {
      const v = value();
      return isFileValue(v) ? v : { kind: "none" as const };
    };
    return (
      <FileParamField
        org={f.props.org}
        repo={f.props.repo}
        spec={spec}
        value={file()}
        error={error()}
        from={f.from()}
        upload={f.upload}
        onChange={change}
      />
    );
  }

  if (spec.secret || (spec.type === "string" && spec.format === "json")) {
    // Whether the text is JSON is said once the box is left, not while it is
    // typed.
    const [left, setLeft] = createSignal(false);
    const problem = () => error() ?? (left() && str() !== "" ? validateField(spec, str()) : null);
    const set = (v: string) => {
      setLeft(false);
      change(v);
    };
    const help = () => (
      <>
        {spec.description}
        <Show when={spec.format === "json"}> Must be valid JSON.</Show>
        <Show when={spec.secret}> {goesTo()}</Show>
      </>
    );
    return (
      <div class="rpd-wide" onFocusOut={() => setLeft(true)}>
        <Field label={label} required={spec.required} help={help()} error={problem()}>
          <Show when={spec.secret} fallback={<Textarea mono rows={4} value={str()} onValue={set} />}>
            <SecretInput value={str()} onValue={set} disabled={f.submitting()} />
          </Show>
        </Field>
      </div>
    );
  }

  const options = spec.options ?? [];
  return (
    <Field class="rpd-cell" label={label} required={spec.required} help={spec.description} error={error()}>
      <Show when={spec.type === "choice" && segmented(options)}>
        <div class="rpd-seg" role="radiogroup" aria-label={spec.name}>
          <For each={options}>
            {(o) => (
              <button
                type="button"
                role="radio"
                aria-checked={str() === o}
                class="rpd-seg-opt"
                classList={{ on: str() === o }}
                onClick={() => change(o)}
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
          onChange={change}
          options={options.map((o) => ({ value: o, label: o }))}
        />
      </Show>
      <Show when={spec.type === "number"}>
        <Input
          mono
          inputmode="decimal"
          value={str()}
          onValue={change}
          placeholder={spec.required ? "" : String(spec.default ?? "")}
        />
      </Show>
      <Show when={spec.type === "string"}>
        {/* An emptied optional string is sent empty, not as its default. */}
        <Input mono value={str()} onValue={change} />
      </Show>
    </Field>
  );
}
