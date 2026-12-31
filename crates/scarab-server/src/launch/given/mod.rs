//! What a dispatch gives a Run besides its text parameters: files and
//! secrets, each checked before the Run's first row and stored after it.

use scarab_pipeline::PipelineIr;

pub mod files;
pub mod secrets;

/// The checked files and secrets of a dispatch; the default for a Run that
/// something else starts.
#[derive(Clone, Copy, Default)]
pub(crate) struct GivenInputs<'a> {
    pub(crate) files: Option<&'a files::CheckedFiles<'a>>,
    pub(crate) secrets: Option<&'a secrets::CheckedSecrets<'a>>,
}

/// Why a Run may not start with what it was given: one message per input.
pub(crate) enum NotStartable {
    Files(Vec<String>),
    Secrets(Vec<String>),
}

impl GivenInputs<'_> {
    /// Whether a Run of `ir` declares an input only a dispatch can give and
    /// is started without it, or one that may not reach fork code.
    pub(crate) fn not_startable(&self, ir: &PipelineIr, fork_code: bool) -> Option<NotStartable> {
        let missing = files::not_given(ir, self.files.is_some());
        if !missing.is_empty() {
            return Some(NotStartable::Files(missing));
        }
        let refused = secrets::not_startable(ir, self.secrets.is_some(), fork_code);
        (!refused.is_empty()).then_some(NotStartable::Secrets(refused))
    }
}
