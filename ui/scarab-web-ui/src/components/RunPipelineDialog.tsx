// The run form (RunForm.tsx) in a dialog, for a run's page: filled in with that
// run's inputs ("New run with these inputs").
//
// Layout: required inputs first, then the optional ones, both in a two-column
// grid so short controls sit side by side; on/off inputs gather at the end of
// their section. The reason is not a pipeline input, so it sits last, apart.
import { For, mergeProps, Show } from "solid-js";
import type { ParamSpec } from "../params";
import Modal, { ModalMessage, ModalSection } from "./Modal";
import Icon from "./Icon";
import BusyButton from "./BusyButton";
import {
  CarriedNotices,
  createRunForm,
  ReadAgain,
  ReasonField,
  RunFormBody,
  RunFormNotices,
  RunFormStatus,
  RunInput,
  type RunFormProps,
} from "./RunForm";

/** Where a filled-in form starts, in words: a tag names one commit, a branch
 * its latest. */
function startsAt(ref: string): string {
  return ref.startsWith("refs/tags/") ? `at tag ${ref.slice("refs/tags/".length)}` : `at the latest commit on ${ref}`;
}

export default function RunPipelineDialog(
  props: RunFormProps & {
    /** The name the header shows, when it is not `pipeline`: a run's pipeline
     * name, which is the file's `name:` when it has one. */
    label?: string;
    onClose: () => void;
  },
) {
  const form = createRunForm(
    mergeProps(props, { onStarted: () => props.onClose() }),
  );
  const { target } = form;
  // The Run pipeline page, for picking another ref when this one cannot be read.
  const launcher = `/${props.org}/${props.repo}/run`;

  const Grid = (p: { specs: ParamSpec[] }) => {
    // On/off inputs read as a group on their own rows after the others.
    const fields = () => p.specs.filter((s) => s.type !== "boolean");
    const switches = () => p.specs.filter((s) => s.type === "boolean");
    return (
      <>
        <Show when={fields().length > 0}>
          <div class="rpd-grid">
            <For each={fields()}>{(s) => <RunInput form={form} spec={s} />}</For>
          </div>
        </Show>
        <Show when={switches().length > 0}>
          <div class="rpd-grid">
            <For each={switches()}>{(s) => <RunInput form={form} spec={s} />}</For>
          </div>
        </Show>
      </>
    );
  };

  return (
    <Modal
      size="wide"
      icon="play"
      eyebrow={`${props.org}/${props.repo} · ${form.where()}`}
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
      busy={form.submitting()}
      onClose={props.onClose}
      footer={
        <>
          <RunFormStatus form={form} error={(e) => <ModalMessage>{e}</ModalMessage>} />
          <span class="sp" />
          <ReadAgain form={form} />
          <button type="button" class="btn btn-ghost" onClick={props.onClose} disabled={form.submitting()}>
            Cancel
          </button>
          <BusyButton
            type="button"
            class="btn btn-primary"
            busy={form.submitting()}
            busyLabel="Starting…"
            onClick={() => void form.submit()}
            disabled={!form.canRun()}
          >
            <Icon icon="play" size={14} /> Run
          </BusyButton>
        </>
      }
    >
      <RunFormNotices
        form={form}
        pickAnother={
          <a href={launcher} onClick={() => props.onClose()}>
            start it from a branch or tag
          </a>
        }
      />
      <RunFormBody
        form={form}
        otherRef={
          <>
            <a href={launcher} onClick={() => props.onClose()}>
              Open Run pipeline
            </a>{" "}
            to pick another branch, tag or commit.
          </>
        }
      >
        <CarriedNotices form={form} />
        <Show when={form.required().length > 0}>
          <ModalSection title="Required">
            <Grid specs={form.required()} />
          </ModalSection>
        </Show>
        <Show when={form.optional().length > 0}>
          <ModalSection title="Optional">
            <Grid specs={form.optional()} />
          </ModalSection>
        </Show>
        <Show when={form.ifaceValue()?.inputs.length === 0}>
          <p class="rpd-none">This pipeline takes no inputs.</p>
        </Show>
        <ModalSection title="Reason">
          <ReasonField
            form={form}
            label="Why this run"
            help="Shown as the run's title. Optional, unless the pipeline's Environment requires a reason."
            placeholder="e.g. Re-run after fixing the registry login"
          />
        </ModalSection>
      </RunFormBody>
    </Modal>
  );
}
