//! What the early deletion of a Run's files needs of the server.

use std::sync::Arc;

use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::RetentionPeriods;

use crate::base::config::{Config, DepotExpiry};
use crate::depot::depot_expiry::RetentionRegistry;

/// What deleting a Run's files needs of the server.
pub struct RunFileDeletions {
    pub db: Arc<PostgresDb>,
    /// `SCARAB_RUN_FILE_DELETION`.
    pub enabled: bool,
    /// Why nothing on this server deletes stored outputs, if so.
    pub outputs_refused: Option<&'static str>,
    /// How long each Run keeps its stored outputs.
    pub outputs_kept: RetentionPeriods,
}

impl RunFileDeletions {
    /// As `config` has it. An error when the file with the retention profiles cannot be
    /// used.
    pub fn of(config: &Config, db: Arc<PostgresDb>) -> Result<Self, String> {
        Ok(Self {
            db,
            enabled: config.run_file_deletion,
            outputs_refused: if config.workspace.is_none() {
                Some("this server has no Data Depot, so it stores no outputs")
            } else if config.depot_expiry != DepotExpiry::On {
                Some(
                    "this server deletes no stored outputs (`SCARAB_DEPOT_EXPIRY`, \
                     `retention.depotExpiry` in the Helm values). Nothing was deleted: ask \
                     again without `outputs`",
                )
            } else {
                None
            },
            outputs_kept: RetentionRegistry::from_config(config)
                .map_err(|e| e.to_string())?
                .pack_periods(),
        })
    }
}
