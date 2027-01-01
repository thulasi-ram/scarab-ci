//! Where in the nesting of `invoke:` a piece of YAML is written, which decides
//! what its names mean.

use std::collections::BTreeSet;

use crate::params::ParamSpec;
use crate::scope::Scope;

/// The scope that the templates written at one level of `invoke:` nesting
/// read (ADR-0076).
pub(crate) struct Level<'a> {
    /// Its `inputs` and its callers; `outputs` and `matrix` are set for each
    /// Step or `with:` that reads them.
    pub(crate) scope: &'a Scope,
    /// The library inlined at this level and the inputs it declares; `None`
    /// for the Pipeline file.
    pub(crate) library: Option<(&'a str, &'a [ParamSpec])>,
    /// This level's inputs bound to a caller's template that reads
    /// `outputs`, directly or through the caller's own inputs: they have no
    /// value until a Step launches, so a `when:` cannot read them.
    pub(crate) late: &'a BTreeSet<String>,
    /// This level's inputs a caller binds to text other than one launch
    /// parameter or caller input passed down unchanged ([`BoundWith::composed`](super::bind::BoundWith::composed)):
    /// they cannot choose a connection. Empty for the Pipeline file.
    pub(crate) composed: &'a BTreeSet<String>,
    /// The Pipeline file's launch parameters (its `interface.inputs`), which
    /// its `${{ inputs.<name> }}` reads; empty inside a library, whose inputs
    /// are in [`library`](Self::library).
    pub(crate) run_params: &'a [ParamSpec],
}

impl<'a> Level<'a> {
    /// The input `inputs.<name>` reads here: one the library declares, or a
    /// launch parameter of the Pipeline file.
    pub(crate) fn declared(&self, name: &str) -> Option<&'a ParamSpec> {
        let declared = match self.library {
            Some((_, inputs)) => inputs,
            None => self.run_params,
        };
        declared.iter().find(|p| p.name == name)
    }
}
