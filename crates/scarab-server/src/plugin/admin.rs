//! What the rest of the server reads of installed Plugins (ADR-0072,
//! ADR-0076 §7): the hash an installation records for its manifest, and the
//! gates `plugin:<installation>/<gate>` compiles to. The org-admin API is
//! `api::plugin::admin`.

use std::collections::BTreeMap;

use scarab_engine::DbError;
use scarab_plugin::{PluginCapability, PluginManifest};
use sha2::{Digest, Sha256};

/// The SHA-256 an installation records for its manifest: of the manifest
/// as serde writes it, so the file's layout does not change it.
pub fn manifest_sha256(manifest: &PluginManifest) -> String {
    let bytes = serde_json::to_vec(manifest).expect("a manifest serializes");
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What `plugin:<installation>/<gate>` resolves to in an org.
#[derive(Default)]
pub(crate) struct GatesForCompile {
    /// Each gate, by `<installation>/<gate>`.
    pub(crate) gates: BTreeMap<String, scarab_pipeline::PluginGateDef>,
    /// The installations this server cannot read, each with why: their
    /// gates resolve to that, and every other installation's as usual.
    pub(crate) unusable: BTreeMap<String, String>,
}

/// The gates `plugin:<installation>/<gate>` resolves to in `org` (ADR-0076
/// §7): each gate declared by an installation whose approved manifest asks
/// for `resolve_gates`, keyed `<installation>/<gate>`. A killed installation's
/// gates still resolve: its gates wait, and expire, as any other's do.
pub(crate) async fn gates_for_compile(
    store: &dyn scarab_plugin::PluginStore,
    org: &str,
) -> Result<GatesForCompile, DbError> {
    let installations = store
        .installations(org)
        .await
        .map_err(|e| DbError::Other(format!("plugin store: {e}")))?;
    let mut out = GatesForCompile {
        gates: BTreeMap::new(),
        unusable: installations
            .unreadable
            .iter()
            .map(|u| (u.name.clone(), u.reason()))
            .collect(),
    };
    for i in installations
        .readable
        .iter()
        .filter(|i| i.org == org && i.manifest.has(PluginCapability::ResolveGates))
    {
        for (gate, def) in &i.manifest.gates {
            out.gates.insert(
                format!("{}/{gate}", i.name),
                scarab_pipeline::PluginGateDef {
                    interface: def.interface.clone(),
                    manifest_sha256: i.manifest_sha256.clone(),
                    connection_slots: Some(
                        i.manifest
                            .connections
                            .iter()
                            .map(|s| s.name.clone())
                            .collect(),
                    ),
                },
            );
        }
    }
    Ok(out)
}
