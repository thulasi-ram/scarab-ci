//! What a dispatch gives a Run besides its text parameters: files and
//! secrets, each checked before the Run's first row and stored after it.

use crate::launch::file_inputs::CheckedFiles;
use crate::launch::governance::AdmissionRefusal;
use crate::launch::{admission, secret_inputs};

/// The checked files and secrets of a dispatch; the default for a Run that
/// something else starts.
#[derive(Clone, Copy, Default)]
pub(crate) struct GivenInputs<'a> {
    pub(crate) files: Option<&'a CheckedFiles<'a>>,
    pub(crate) secrets: Option<&'a secret_inputs::CheckedSecrets<'a>>,
}

impl GivenInputs<'_> {
    /// The refusal of a Run of `ir` that declares an input only a dispatch
    /// can give and was started without it, or that no secret may reach.
    pub(crate) fn refusal(
        &self,
        ir: &scarab_pipeline::PipelineIr,
        fork_code: bool,
    ) -> Option<AdmissionRefusal> {
        admission::file_input_refusal(ir, self.files.is_some())
            .or_else(|| secret_inputs::refusal(ir, self.secrets.is_some(), fork_code))
    }
}
