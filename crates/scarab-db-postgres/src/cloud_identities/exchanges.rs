//! [`StepCredentialExchangeStore`] on Postgres (migrations 0138, 0155,
//! 0170, 0177 and 0182): one row per open exchange, keyed by the SHA-256 of its token.

use async_trait::async_trait;
use scarab_cloud_identity::signing::{CredentialEnvironment, CredentialStep};
use scarab_cloud_identity::{
    CloudIdentityError, CloudIdentityId, CloudIdentityName, CloudIdentityTargetName, CloudRefusal,
    ExchangeAnswers, StepCredentialExchange, StepCredentialExchangeStore, MAX_EXCHANGE_CALLS,
    MAX_EXCHANGE_RESPONSE_STRINGS,
};
use scarab_project::EnvironmentId;
use sqlx::Row;

use crate::PostgresDb;

const COLUMNS: &str = "token_sha256, installation_id, identity_id, identity_name, org, project, \
     repository_id, environment_id, environment_name, run_id, attempt_id, step_id, settings, \
     certificate, created_at, expires_at, target, before_approval_environment_id";

fn store_err(e: sqlx::Error) -> CloudIdentityError {
    CloudIdentityError::Backend(e.to_string())
}

/// A stored row, read back through the rules its parts follow: a row that
/// breaks one is reported, never served.
fn exchange_from_row(
    row: sqlx::postgres::PgRow,
) -> Result<StepCredentialExchange, CloudIdentityError> {
    let corrupt = |what: String| {
        CloudIdentityError::Backend(format!("`step_credential_exchanges` holds a row {what}"))
    };
    let identity_id: String = row.try_get("identity_id").map_err(store_err)?;
    let identity_name: String = row.try_get("identity_name").map_err(store_err)?;
    let target: Option<String> = row.try_get("target").map_err(store_err)?;
    let environment_id: Option<String> = row.try_get("environment_id").map_err(store_err)?;
    let environment_name: Option<String> = row.try_get("environment_name").map_err(store_err)?;
    let before_approval_id: Option<String> = row
        .try_get("before_approval_environment_id")
        .map_err(store_err)?;
    let parsed = |id: &str| {
        EnvironmentId::parse(id)
            .map_err(|e| corrupt(format!("with an Environment id it cannot read: {e}")))
    };
    let environment = match (environment_id, environment_name, before_approval_id) {
        (Some(id), Some(name), None) => CredentialEnvironment::Admitted {
            id: parsed(&id)?,
            name,
        },
        (None, None, Some(id)) => CredentialEnvironment::BeforeApproval { id: parsed(&id)? },
        (_, _, None) => CredentialEnvironment::None,
        (_, _, Some(_)) => return Err(corrupt("with two Environments".into())),
    };
    let repository_id = row
        .try_get::<Option<i64>, _>("repository_id")
        .map_err(store_err)?
        .map(u64::try_from)
        .transpose()
        .map_err(|_| corrupt("with a negative repository id".into()))?;
    let settings = match row
        .try_get::<serde_json::Value, _>("settings")
        .map_err(store_err)?
    {
        serde_json::Value::Object(map) => map,
        _ => return Err(corrupt("whose settings are not an object".into())),
    };
    Ok(StepCredentialExchange {
        token_sha256: row.try_get("token_sha256").map_err(store_err)?,
        installation_id: row.try_get("installation_id").map_err(store_err)?,
        identity_id: CloudIdentityId::parse(&identity_id)
            .map_err(|e| corrupt(format!("it cannot read: {e}")))?,
        identity_name: CloudIdentityName::parse(&identity_name)
            .map_err(|e| corrupt(format!("it cannot read: {e}")))?,
        target: target
            .as_deref()
            .map(CloudIdentityTargetName::parse)
            .transpose()
            .map_err(|e| corrupt(format!("it cannot read: {e}")))?,
        step: CredentialStep {
            org: row.try_get("org").map_err(store_err)?,
            project: row.try_get("project").map_err(store_err)?,
            repository_id,
            environment,
            run_id: row.try_get("run_id").map_err(store_err)?,
            attempt: row.try_get("attempt_id").map_err(store_err)?,
            step_id: row.try_get("step_id").map_err(store_err)?,
        },
        settings,
        certificate_der: row.try_get("certificate").map_err(store_err)?,
        created_at: row.try_get("created_at").map_err(store_err)?,
        expires_at: row.try_get("expires_at").map_err(store_err)?,
    })
}

#[async_trait]
impl StepCredentialExchangeStore for PostgresDb {
    async fn start_exchange(
        &self,
        exchange: &StepCredentialExchange,
        now: i64,
    ) -> Result<(), CloudIdentityError> {
        let step = &exchange.step;
        let repository_id = step
            .repository_id
            .map(i64::try_from)
            .transpose()
            .map_err(|_| {
                CloudIdentityError::Invalid(format!(
                    "the forge's id of repository `{}/{}` is too large",
                    step.org, step.project
                ))
            })?;
        // The Environment's id and its name when it admitted the Step, or its
        // id in `before_approval_environment_id` alone. A server from before
        // that column reads the second as no Environment, and never signs that
        // the Environment admitted a Step it did not.
        let (environment_id, environment_name, before_approval_id) = match &step.environment {
            CredentialEnvironment::None => (None, None, None),
            CredentialEnvironment::Admitted { id, name } => {
                (Some(id.as_str()), Some(name.as_str()), None)
            }
            CredentialEnvironment::BeforeApproval { id } => (None, None, Some(id.as_str())),
        };
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        sqlx::query("DELETE FROM step_credential_exchanges WHERE expires_at < $1")
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        sqlx::query(
            "INSERT INTO step_credential_exchanges
                 (token_sha256, installation_id, identity_id, identity_name, org, project,
                  environment_id, environment_name, run_id, attempt_id, step_id, settings,
                  certificate, created_at, expires_at, repository_id, target,
                  before_approval_environment_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, NULL, $13, $14,
                     $15, $16, $17)",
        )
        .bind(&exchange.token_sha256)
        .bind(&exchange.installation_id)
        .bind(exchange.identity_id.as_str())
        .bind(exchange.identity_name.as_str())
        .bind(&step.org)
        .bind(&step.project)
        .bind(environment_id)
        .bind(environment_name)
        .bind(&step.run_id)
        .bind(&step.attempt)
        .bind(&step.step_id)
        .bind(serde_json::Value::Object(exchange.settings.clone()))
        .bind(exchange.created_at)
        .bind(exchange.expires_at)
        .bind(repository_id)
        .bind(exchange.target.as_ref().map(|t| t.as_str()))
        .bind(before_approval_id)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        tx.commit().await.map_err(store_err)
    }

    async fn open_exchange(
        &self,
        token_sha256: &str,
        installation_id: &str,
        now: i64,
    ) -> Result<Option<StepCredentialExchange>, CloudIdentityError> {
        sqlx::query(&format!(
            "UPDATE step_credential_exchanges SET calls = calls + 1
             WHERE token_sha256 = $1 AND installation_id = $2 AND expires_at > $3
               AND calls < $4
             RETURNING {COLUMNS}"
        ))
        .bind(token_sha256)
        .bind(installation_id)
        .bind(now)
        .bind(MAX_EXCHANGE_CALLS)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?
        .map(exchange_from_row)
        .transpose()
    }

    async fn record_exchange_certificate(
        &self,
        token_sha256: &str,
        installation_id: &str,
        certificate_der: &[u8],
        now: i64,
    ) -> Result<bool, CloudIdentityError> {
        let updated = sqlx::query(
            "UPDATE step_credential_exchanges SET certificate = $4
             WHERE token_sha256 = $1 AND installation_id = $2 AND expires_at > $3
               AND certificate IS NULL",
        )
        .bind(token_sha256)
        .bind(installation_id)
        .bind(now)
        .bind(certificate_der)
        .execute(self.pool())
        .await
        .map_err(store_err)?;
        Ok(updated.rows_affected() == 1)
    }

    async fn record_exchange_response_strings(
        &self,
        token_sha256: &str,
        installation_id: &str,
        strings: &[String],
        now: i64,
    ) -> Result<bool, CloudIdentityError> {
        // Appended, each once in the order first seen, the first
        // MAX_EXCHANGE_RESPONSE_STRINGS kept. The row lock orders two
        // responses recorded at once.
        let updated = sqlx::query(
            "UPDATE step_credential_exchanges SET response_strings = ARRAY(
                 SELECT s FROM unnest(response_strings || $4::text[]) WITH ORDINALITY AS t(s, n)
                 GROUP BY s ORDER BY min(n) LIMIT $5),
                 refused_status = NULL, refused_error_type = NULL
             WHERE token_sha256 = $1 AND installation_id = $2 AND expires_at > $3",
        )
        .bind(token_sha256)
        .bind(installation_id)
        .bind(now)
        .bind(strings)
        .bind(MAX_EXCHANGE_RESPONSE_STRINGS as i64)
        .execute(self.pool())
        .await
        .map_err(store_err)?;
        Ok(updated.rows_affected() == 1)
    }

    async fn record_exchange_refusal(
        &self,
        token_sha256: &str,
        installation_id: &str,
        refusal: &CloudRefusal,
        now: i64,
    ) -> Result<(), CloudIdentityError> {
        sqlx::query(
            "UPDATE step_credential_exchanges SET refused_status = $4, refused_error_type = $5
             WHERE token_sha256 = $1 AND installation_id = $2 AND expires_at > $3",
        )
        .bind(token_sha256)
        .bind(installation_id)
        .bind(now)
        .bind(i32::from(refusal.status))
        .bind(&refusal.error_type)
        .execute(self.pool())
        .await
        .map_err(store_err)?;
        Ok(())
    }

    async fn end_exchange(
        &self,
        token_sha256: &str,
    ) -> Result<Option<ExchangeAnswers>, CloudIdentityError> {
        let ended: Option<(Vec<String>, Option<i32>, Option<String>)> = sqlx::query_as(
            "DELETE FROM step_credential_exchanges WHERE token_sha256 = $1
             RETURNING response_strings, refused_status, refused_error_type",
        )
        .bind(token_sha256)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        Ok(ended.map(|(strings, status, error_type)| ExchangeAnswers {
            carried: strings.into_iter().collect(),
            refusal: status
                .and_then(|status| u16::try_from(status).ok())
                .map(|status| CloudRefusal { status, error_type }),
        }))
    }
}
