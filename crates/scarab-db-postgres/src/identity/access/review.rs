//! Who has access to what, for an access review (ADR-0111 §5): every grant as
//! one row, and the people they name. The grants are one statement, of one
//! snapshot. An install can have millions, a role for each person in each
//! repository, so they are read a batch at a time.

use std::collections::BTreeMap;
use std::time::Duration;

use futures::TryStreamExt;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use tokio::sync::{mpsc, SemaphorePermit};

use scarab_identity::{names_a_group, ForgeLogin, IdentityError};

use crate::{identity_err, PostgresDb};

/// One thing that gives somebody access, or a place that names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessGrant {
    /// What it is: `org_role`, `api_token`, and so on, as the API returns it.
    pub kind: String,
    /// Whom it names, as it is stored: an id, or a handle in an old row. `None`
    /// for a group on an approver list and a team member nobody signed in as.
    pub person: Option<String>,
    /// `None`: every org.
    pub org: Option<String>,
    pub repository: Option<String>,
    pub environment: Option<String>,
    /// The group's, token's, app's or service account's name, or the login of a
    /// team member nobody signed in as.
    pub name: Option<String>,
    pub role: Option<String>,
    /// Where it came from.
    pub origin: Option<String>,
    /// Who gave it, as it is stored.
    pub given_by: Option<String>,
    /// Who answers for a service account, as it is stored.
    pub contact: Option<String>,
    pub created_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
    /// When the forge listed the team's members.
    pub read_at: Option<i64>,
}

/// A person or service account a review names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewedPerson {
    pub id: String,
    pub handle: String,
    /// `provider:login` of each linked account; only the provider where the
    /// login is an email address.
    pub accounts: Vec<String>,
    pub last_sign_in: Option<i64>,
    pub removed_at: Option<i64>,
}

/// Somebody an owners entry may name: whether it does is the login provider's
/// rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerCandidate {
    pub id: String,
    /// Their id and handle, and those of the Principals folded into theirs.
    pub names: Vec<String>,
    /// `(provider, email)` of each linked account with a verified email.
    pub emails: Vec<(String, String)>,
}

/// Whose access to review.
#[derive(Debug, Clone, Default)]
pub struct AccessReviewOf {
    /// `None`: every org.
    pub org: Option<String>,
    pub now_ms: i64,
    /// Whoever signs in reads every org.
    pub everyone_reads: bool,
    /// Match the members of forge teams to people.
    pub logins: Vec<ForgeLogin>,
    /// Ids to look up with the people of the first batch.
    pub also: Vec<String>,
}

/// A part of the review.
#[derive(Debug, Default)]
pub struct AccessReview {
    pub grants: Vec<AccessGrant>,
    /// By each name a grant uses.
    pub people: BTreeMap<String, ReviewedPerson>,
    /// Nothing comes after it. A review that stops without one is not whole.
    pub last: bool,
}

/// How many grants a batch has.
const BATCH: usize = 1_000;

/// How long a batch waits for the reader to take the one before it. The review
/// holds a connection meanwhile.
const READER_WAIT: Duration = Duration::from_secs(60);

/// How long the whole review takes at most: a slow reader could take each batch
/// in time and hold the connection, and its snapshot, for a day.
const REVIEW_LIMIT: Duration = Duration::from_secs(10 * 60);

/// `$1` the org, or NULL for all; `$2` now; `$3`, `$4` the login providers and
/// their forges; `$5` whether whoever signs in reads every org.
const GRANTS: &str = "
    SELECT 'all_orgs_role' AS kind, a.principal_id AS person, NULL::text AS org,
           NULL::text AS repository, NULL::text AS environment, NULL::text AS name, a.role,
           'native' AS origin, a.granted_by AS given_by, NULL::text AS contact,
           a.granted_at AS created_at, NULL::bigint AS last_used_at, NULL::bigint AS expires_at,
           NULL::bigint AS read_at
      FROM all_orgs_roles a
    UNION ALL
    SELECT CASE WHEN b.project = '' THEN 'org_role' ELSE 'repository_role' END, b.subject, b.org,
           NULLIF(b.project, ''), NULL, NULL, b.role,
           b.origin || COALESCE(':' || b.imported_via, ''), NULL, NULL, NULL, NULL, NULL, NULL
      FROM rbac_bindings b
     WHERE b.role IS NOT NULL AND ($1::text IS NULL OR b.org = $1)
    UNION ALL
    SELECT 'approver', CASE WHEN g.name IS NULL AND t.path IS NULL THEN e.entry END, l.org,
           l.project, l.environment, COALESCE(g.name, t.path), NULL,
           CASE WHEN l.project IS NULL THEN 'environment' ELSE 'repository' END,
           NULL, NULL, NULL, NULL, NULL, NULL
      FROM (SELECT org, name AS environment, NULL::text AS project, approvers
              FROM org_environments
            UNION ALL
            SELECT org, environment, project, approvers FROM environment_project_overlays) l
     CROSS JOIN LATERAL unnest(l.approvers) AS e (entry)
      LEFT JOIN org_groups g ON g.id = e.entry AND g.org = l.org
      LEFT JOIN forge_groups t ON t.id = e.entry AND t.org = l.org
     WHERE $1::text IS NULL OR l.org = $1
    UNION ALL
    SELECT 'group_member', m.principal_id, g.org, NULL, NULL, g.name, NULL, 'group', m.added_by,
           NULL, m.added_at, NULL, NULL, NULL
      FROM org_group_members m JOIN org_groups g ON g.id = m.group_id
     WHERE $1::text IS NULL OR g.org = $1
    UNION ALL
    SELECT 'group_member', i.principal_id, t.org, NULL, NULL,
           t.path || CASE WHEN i.principal_id IS NULL
                          THEN ': ' || (m.member ->> 'login') ELSE '' END,
           NULL, 'forge_team', NULL, NULL, NULL, NULL, NULL, t.read_at
      FROM forge_groups t
     CROSS JOIN LATERAL jsonb_array_elements(t.members) AS m (member)
      LEFT JOIN LATERAL (
           SELECT i.principal_id
             FROM unnest($3::text[], $4::text[]) AS l (provider, forge_url)
             JOIN principal_identities i
               ON i.provider = l.provider AND i.external_id = m.member ->> 'id'
            WHERE l.forge_url = t.forge_url
            ORDER BY i.principal_id LIMIT 1) i ON TRUE
     WHERE $1::text IS NULL OR t.org = $1
    UNION ALL
    SELECT 'maintainer', m.principal_id, e.org, NULL, e.name, NULL, NULL, 'native', m.granted_by,
           NULL, m.granted_at, NULL, NULL, NULL
      FROM environment_maintainers m JOIN org_environments e ON e.id = m.environment_id
     WHERE $1::text IS NULL OR e.org = $1
    UNION ALL
    SELECT CASE WHEN k.kind = 'service' THEN 'service_account_token' ELSE 'api_token' END,
           k.owner_subject, k.scope_org, NULLIF(k.scope_project, ''), NULL, k.name, k.role,
           k.kind, k.created_by, s.contact, k.created_at, k.last_used_at, k.expires_at, NULL
      FROM api_tokens k LEFT JOIN service_accounts s ON s.principal_id = k.owner_subject
     WHERE k.revoked_at IS NULL AND k.expires_at > $2 AND k.oauth_grant_id IS NULL
       AND s.deleted_at IS NULL AND ($1::text IS NULL OR k.scope_org = $1)
    UNION ALL
    SELECT 'connected_app', o.principal_subject, o.org, NULL, NULL, o.client_host, o.role,
           'consent', NULL, NULL, o.created_at, o.last_used_at, o.expires_at, NULL
      FROM oauth_grants o
     WHERE o.revoked_at IS NULL AND o.expires_at > $2 AND ($1::text IS NULL OR o.org = $1)
    UNION ALL
    SELECT 'service_account_role', s.principal_id, s.org, NULLIF(r.project, ''), NULL, s.name,
           r.role, 'native', r.given_by, s.contact, r.given_at, NULL, NULL, NULL
      FROM service_accounts s LEFT JOIN service_account_roles r ON r.principal_id = s.principal_id
     WHERE s.deleted_at IS NULL AND ($1::text IS NULL OR s.org = $1)
    UNION ALL
    SELECT 'reads_without_role', p.id, $1, NULL, NULL, NULL, 'viewer', 'sign_in_reads', NULL, NULL,
           p.claimed_at, NULL, NULL, NULL
      FROM principals p
     WHERE $5 AND p.kind = 'person' AND p.merged_into IS NULL AND p.claimed_at IS NOT NULL
       AND p.removed_at IS NULL
       AND NOT EXISTS (SELECT 1 FROM all_orgs_roles a WHERE a.principal_id = p.id)
       AND NOT EXISTS (SELECT 1 FROM rbac_bindings b
                        WHERE b.subject = p.id AND b.org = $1 AND b.project = ''
                          AND b.role IS NOT NULL)
    ORDER BY org NULLS FIRST, kind, repository NULLS FIRST, environment, person, name, created_at";

impl PostgresDb {
    /// Who has access, in batches. The first has the people of
    /// [`AccessReviewOf::also`]. Reading stops when the receiver is dropped,
    /// takes nothing for [`READER_WAIT`], or after [`REVIEW_LIMIT`]; `slot` is given back then.
    pub fn access_review(
        &self,
        of: AccessReviewOf,
        slot: SemaphorePermit<'static>,
    ) -> mpsc::Receiver<Result<AccessReview, IdentityError>> {
        let (tx, rx) = mpsc::channel(1);
        let pool = self.pool().clone();
        tokio::spawn(async move {
            let _slot = slot;
            let reading = send_batches(&pool, &of, &tx);
            match tokio::time::timeout(REVIEW_LIMIT, reading).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let _ = tokio::time::timeout(READER_WAIT, tx.send(Err(e))).await;
                }
                Err(_) => tracing::warn!("an access review was not read within 10 minutes"),
            }
        });
        rx
    }

    /// The people who signed in and whom one of the owners `entries` may name,
    /// by id, handle or verified email, ignoring case.
    pub async fn owner_candidates(
        &self,
        entries: &[String],
    ) -> Result<Vec<OwnerCandidate>, IdentityError> {
        // An entry by email may have a provider before it: `okta:ada@...`.
        let typed: Vec<String> = entries
            .iter()
            .flat_map(|e| {
                let address = e.rsplit_once(':').map(|(_, a)| a);
                [Some(e.as_str()), address.filter(|a| a.contains('@'))]
            })
            .flatten()
            .map(str::to_lowercase)
            .collect();
        let rows = sqlx::query(
            "WITH RECURSIVE hit AS (
                 SELECT id, merged_into FROM principals
                  WHERE kind = 'person' AND (id = ANY($1) OR lower(handle) = ANY($1))
                 UNION
                 SELECT p.id, p.merged_into FROM principals p
                   JOIN principal_identities i ON i.principal_id = p.id
                  WHERE i.email_verified AND lower(i.email) = ANY($1)
                 UNION
                 SELECT p.id, p.merged_into FROM hit h JOIN principals p ON p.id = h.merged_into
             ), folded AS (
                 SELECT p.id AS person, p.id, p.handle
                   FROM hit h JOIN principals p ON p.id = h.id
                  WHERE p.merged_into IS NULL AND p.claimed_at IS NOT NULL
                 UNION
                 SELECT f.person, p.id, p.handle
                   FROM folded f JOIN principals p ON p.merged_into = f.id
             )
             SELECT f.person, array_agg(f.id) || array_agg(f.handle) AS names,
                    (SELECT COALESCE(jsonb_agg(jsonb_build_array(i.provider, i.email)), '[]')
                       FROM principal_identities i
                      WHERE i.principal_id = f.person AND i.email_verified
                        AND i.email IS NOT NULL) AS emails
               FROM folded f GROUP BY f.person ORDER BY f.person",
        )
        .bind(&typed)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        rows.iter()
            .map(|r| {
                Ok(OwnerCandidate {
                    id: r.get("person"),
                    names: r.get("names"),
                    emails: serde_json::from_value(r.get("emails"))
                        .map_err(|e| IdentityError::Issuance(format!("verified emails: {e}")))?,
                })
            })
            .collect()
    }
}

async fn send_batches(
    pool: &PgPool,
    of: &AccessReviewOf,
    tx: &mpsc::Sender<Result<AccessReview, IdentityError>>,
) -> Result<(), IdentityError> {
    let (providers, forges): (Vec<&str>, Vec<&str>) = of
        .logins
        .iter()
        .map(|l| (l.provider.as_str(), l.forge_url.as_str()))
        .unzip();
    let mut rows = sqlx::query(GRANTS)
        .bind(&of.org)
        .bind(of.now_ms)
        .bind(&providers)
        .bind(&forges)
        .bind(of.everyone_reads)
        .fetch(pool);
    let mut also = of.also.as_slice();
    loop {
        let mut batch = AccessReview::default();
        while batch.grants.len() < BATCH && !batch.last {
            match rows.try_next().await.map_err(identity_err)? {
                Some(row) => batch.grants.push(grant(&row)),
                None => batch.last = true,
            }
        }
        let mut names: Vec<&String> = batch
            .grants
            .iter()
            .flat_map(|g| [&g.person, &g.given_by, &g.contact])
            .flatten()
            .filter(|name| !names_a_group(name))
            .chain(std::mem::take(&mut also))
            .collect();
        names.sort();
        names.dedup();
        batch.people = reviewed_people(pool, &names).await?;
        let last = batch.last;
        // The reader left, or stopped reading: it sees no last batch.
        let taken = tokio::time::timeout(READER_WAIT, tx.send(Ok(batch))).await;
        if last || !matches!(taken, Ok(Ok(()))) {
            return Ok(());
        }
    }
}

fn grant(r: &PgRow) -> AccessGrant {
    AccessGrant {
        kind: r.get("kind"),
        person: r.get("person"),
        org: r.get("org"),
        repository: r.get("repository"),
        environment: r.get("environment"),
        name: r.get("name"),
        role: r.get("role"),
        origin: r.get("origin"),
        given_by: r.get("given_by"),
        contact: r.get("contact"),
        created_at: r.get("created_at"),
        last_used_at: r.get("last_used_at"),
        expires_at: r.get("expires_at"),
        read_at: r.get("read_at"),
    }
}

/// The people `names` (ids, or handles in old rows) stand for, merges
/// followed.
async fn reviewed_people(
    pool: &PgPool,
    names: &[&String],
) -> Result<BTreeMap<String, ReviewedPerson>, IdentityError> {
    let rows = sqlx::query(
        "WITH RECURSIVE named AS (
             SELECT n.name, p.id = n.name AS by_id, p.id, p.merged_into
               FROM unnest($1::text[]) AS n (name)
               JOIN principals p ON p.id = n.name OR p.handle = n.name
             UNION
             SELECT n.name, n.by_id, p.id, p.merged_into
               FROM named n JOIN principals p ON p.id = n.merged_into
         )
         SELECT DISTINCT ON (n.name) n.name, p.id, p.handle, p.removed_at,
                i.last_login_at, i.accounts
           FROM named n JOIN principals p ON p.id = n.id
           LEFT JOIN LATERAL (
                SELECT max(last_login_at) AS last_login_at,
                       array_agg(provider || CASE WHEN handle LIKE '%@%' THEN ''
                                                  ELSE ':' || handle END
                                 ORDER BY provider) AS accounts
                  FROM principal_identities WHERE principal_id = p.id) i ON TRUE
          WHERE n.merged_into IS NULL
          ORDER BY n.name, n.by_id DESC",
    )
    .bind(names)
    .fetch_all(pool)
    .await
    .map_err(identity_err)?;
    Ok(rows
        .iter()
        .map(|r| {
            let person = ReviewedPerson {
                id: r.get("id"),
                handle: r.get("handle"),
                accounts: r
                    .get::<Option<Vec<String>>, _>("accounts")
                    .unwrap_or_default(),
                last_sign_in: r.get("last_login_at"),
                removed_at: r.get("removed_at"),
            };
            (r.get("name"), person)
        })
        .collect())
}
