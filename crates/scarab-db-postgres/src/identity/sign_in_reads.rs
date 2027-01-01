//! What a person who signs in may read without a role (ADR-0111 §1, migration
//! 0189): the one stored word, which the server reads at start.

use scarab_identity::{IdentityError, SecurityEvent};

use crate::security_events::insert_security_event;
use crate::{identity_err, PostgresDb};

impl PostgresDb {
    /// The stored word, as it is; `None` when the row is missing.
    pub async fn sign_in_reads(&self) -> Result<Option<String>, IdentityError> {
        sqlx::query_scalar("SELECT value FROM sign_in_reads")
            .fetch_optional(self.pool())
            .await
            .map_err(identity_err)
    }

    /// Store that a role is needed to read, with `event` in the same
    /// transaction. `false`, with nothing written, when it is stored already:
    /// of two servers that start at once, one records it.
    pub async fn require_a_role_to_read(
        &self,
        event: &SecurityEvent,
    ) -> Result<bool, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        let written = sqlx::query(
            "INSERT INTO sign_in_reads (value) VALUES ('roles')
             ON CONFLICT (only_row) DO UPDATE SET value = EXCLUDED.value
             WHERE sign_in_reads.value <> EXCLUDED.value",
        )
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?
        .rows_affected();
        if written == 0 {
            return Ok(false);
        }
        insert_security_event(&mut *tx, event)
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(true)
    }
}
