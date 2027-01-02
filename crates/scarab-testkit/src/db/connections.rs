//! The InMemoryDb's `ForgeConnectionStore` impl.

use async_trait::async_trait;

use super::{DeliveryRow, InMemoryDb, InMemoryState};

impl InMemoryState {
    pub(super) fn put_connection(
        &mut self,
        conn: &scarab_forge::ForgeConnection,
    ) -> Result<(), scarab_forge::RegistryError> {
        // Mirrors Postgres: a known account id and login survive a writer
        // that does not know them, unless the connection moved to another
        // host or a Forgejo connection's org changed (its account is the one
        // the org names).
        let mut conn = conn.clone();
        // Mirrors Postgres (migration 0134): a write of an existing
        // connection keeps the GitHub App it names, and a connection may
        // name only a registered App (the foreign key).
        if let Some(prev) = self.forge_connections.get(&conn.id) {
            if scarab_forge::github_app_of_credential_ref(&prev.credential_ref).is_some()
                || scarab_forge::github_app_of_credential_ref(&conn.credential_ref).is_some()
            {
                conn.credential_ref = prev.credential_ref.clone();
            }
        }
        if let Some(app) = scarab_forge::github_app_of(&conn) {
            if !self.github_apps.contains_key(&app) {
                return Err(scarab_forge::RegistryError::Store(format!(
                    "connection `{}` names GitHub App {app}, which is not registered",
                    conn.id
                )));
            }
        }
        if let Some(prev) = self.forge_connections.get(&conn.id).filter(|prev| {
            prev.base_url == conn.base_url
                && (conn.kind == scarab_forge::ForgeKind::GitHub || prev.org == conn.org)
        }) {
            if conn.account_id.is_none() {
                conn.account_id = prev.account_id;
            }
            if conn.account_login.is_none() {
                conn.account_login = prev.account_login.clone();
            }
        }
        if let Some(org) = &conn.org {
            self.orgs.insert(org.clone());
        }
        self.forge_connections.insert(conn.id.clone(), conn);
        Ok(())
    }

    fn get_connection(
        &self,
        id: &str,
    ) -> Result<Option<scarab_forge::ForgeConnection>, scarab_forge::RegistryError> {
        Ok(self.forge_connections.get(id).cloned())
    }

    fn list_connections(
        &mut self,
    ) -> Result<Vec<scarab_forge::ForgeConnection>, scarab_forge::RegistryError> {
        let mut out: Vec<_> = self.forge_connections.values().cloned().collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    fn delete_connection(&mut self, id: &str) -> Result<(), scarab_forge::RegistryError> {
        self.forge_connections.remove(id);
        self.forge_repos.retain(|_, (conn, _, _)| conn != id);
        let bound: std::collections::HashSet<(String, String)> =
            self.forge_repos.keys().cloned().collect();
        self.forge_repo_unreachable.retain(|k, _| bound.contains(k));
        self.forge_repo_hooks.retain(|k, _| bound.contains(k));
        self.forge_repo_ids.retain(|k, _| bound.contains(k));
        self.forge_config_owned.remove(id);
        Ok(())
    }

    fn upsert_repo_binding(
        &mut self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        org: &str,
        project: &str,
    ) -> Result<(), scarab_forge::RegistryError> {
        let key = (repo.owner.clone(), repo.name.clone());
        // Mirrors Postgres: an assigned connection binds only its Org's repos,
        // checked under the same hold as the write.
        if let Some(conn_org) = self
            .forge_connections
            .get(connection_id)
            .and_then(|c| c.org.clone())
        {
            if repo.owner != conn_org || org != conn_org {
                return Err(scarab_forge::RegistryError::OrgMismatch {
                    connection: connection_id.to_string(),
                    connection_org: conn_org,
                    owner: repo.owner.clone(),
                    name: repo.name.clone(),
                });
            }
        }
        // Mirrors Postgres: one spelling per repository in an Org (flow
        // audit L29), Orgs named exactly; a binding that exists is bound
        // again whatever other spelling there is.
        let other = self.forge_repos.iter().find(|((o, n), (_, bound_org, _))| {
            bound_org == org
                && scarab_forge::project_name_key(n) == scarab_forge::project_name_key(&repo.name)
                && (o != &repo.owner || n != &repo.name)
        });
        if let (Some(((owner, name), _)), false) = (other, self.forge_repos.contains_key(&key)) {
            return Err(scarab_forge::RegistryError::SpelledOtherwise {
                owner: repo.owner.clone(),
                name: repo.name.clone(),
                bound: format!("{owner}/{name}"),
            });
        }
        // Mirrors the Postgres guard (git-bug 19b0a45): a re-bind moves the
        // repo only off a connection that does not serve its owner (an
        // unassigned one, or another Org's), never off its own Org's.
        if let Some((holder, _, _)) = self.forge_repos.get(&key) {
            let holder_assigned = self
                .forge_connections
                .get(holder)
                .is_some_and(|c| c.org.as_deref() == Some(repo.owner.as_str()));
            if holder != connection_id && holder_assigned {
                return Err(scarab_forge::RegistryError::BoundElsewhere {
                    owner: repo.owner.clone(),
                    name: repo.name.clone(),
                    connection: holder.clone(),
                });
            }
        }
        self.forge_repo_unreachable.remove(&key);
        // Mirrors Postgres: a repo that moves loses its hook state and its
        // forge id.
        if self
            .forge_repos
            .get(&key)
            .is_none_or(|(holder, _, _)| holder != connection_id)
        {
            self.forge_repo_hooks.remove(&key);
            self.forge_repo_ids.remove(&key);
        }
        self.forge_repos.insert(
            key,
            (
                connection_id.to_string(),
                org.to_string(),
                project.to_string(),
            ),
        );
        Ok(())
    }

    fn unbind_repo(
        &mut self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
    ) -> Result<(), scarab_forge::RegistryError> {
        let key = (repo.owner.clone(), repo.name.clone());
        if self
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id)
        {
            self.forge_repos.remove(&key);
            self.forge_repo_unreachable.remove(&key);
            self.forge_repo_hooks.remove(&key);
            self.forge_repo_ids.remove(&key);
        }
        Ok(())
    }

    fn record_repo_forge_id(
        &mut self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        forge_repo_id: u64,
        read: scarab_forge::ForgeIdRead,
    ) -> Option<u64> {
        let key = (repo.owner.clone(), repo.name.clone());
        let bound = self
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id);
        bound.then(|| {
            let (id, by_admin) = self
                .forge_repo_ids
                .entry(key)
                .or_insert((forge_repo_id, false));
            *by_admin |= read == scarab_forge::ForgeIdRead::ByAdmin && *id == forge_repo_id;
            *id
        })
    }

    fn repos_with_forge_id(
        &self,
        kind: scarab_forge::ForgeKind,
        forge_repo_id: u64,
    ) -> Vec<scarab_forge::RepoRef> {
        let mut out: Vec<_> = self
            .forge_repo_ids
            .iter()
            .filter(|(key, (id, _))| {
                *id == forge_repo_id
                    && self
                        .forge_repos
                        .get(*key)
                        .and_then(|(c, _, _)| self.forge_connections.get(c))
                        .is_some_and(|c| c.kind == kind)
            })
            .map(|((owner, name), _)| scarab_forge::RepoRef {
                owner: owner.clone(),
                name: name.clone(),
            })
            .collect();
        out.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
        out
    }

    fn set_repo_hook(
        &mut self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        hook: scarab_forge::RepoHook,
        now: i64,
    ) -> Result<(), scarab_forge::RegistryError> {
        use scarab_forge::RepoHook::{Own, Shared};
        let key = (repo.owner.clone(), repo.name.clone());
        if self
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id)
        {
            // Mirrors Postgres: stamped on the step from shared to own, kept
            // while own, cleared otherwise.
            let moved_at = match (self.forge_repo_hooks.get(&key), hook) {
                (Some((Shared, _)), Own) => Some(now),
                (Some((Own, at)), Own) => *at,
                _ => None,
            };
            self.forge_repo_hooks.insert(key, (hook, moved_at));
        }
        Ok(())
    }

    /// Mirrors Postgres: every repo bound through `connection_id` has no
    /// hook recorded, no move time and no forge id.
    fn forget_repo_forge_state(
        &mut self,
        connection_id: &str,
    ) -> Result<(), scarab_forge::RegistryError> {
        let bound = &self.forge_repos;
        let elsewhere = |key: &_| {
            bound
                .get(key)
                .is_none_or(|(conn, _, _)| conn != connection_id)
        };
        self.forge_repo_hooks.retain(|key, _| elsewhere(key));
        self.forge_repo_ids.retain(|key, _| elsewhere(key));
        Ok(())
    }

    fn repo_hooks(
        &self,
        connection_id: &str,
    ) -> Result<
        Vec<(scarab_forge::RepoRef, Option<scarab_forge::RepoHook>)>,
        scarab_forge::RegistryError,
    > {
        Ok(self
            .repos_of(connection_id)?
            .into_iter()
            .map(|r| {
                let hook = self
                    .forge_repo_hooks
                    .get(&(r.owner.clone(), r.name.clone()))
                    .map(|(hook, _)| *hook);
                (r, hook)
            })
            .collect())
    }

    fn mark_repo_unreachable(
        &mut self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        at: i64,
    ) -> Result<(), scarab_forge::RegistryError> {
        let key = (repo.owner.clone(), repo.name.clone());
        if self
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id)
        {
            self.forge_repo_unreachable.entry(key).or_insert(at);
        }
        Ok(())
    }

    fn clear_repo_unreachable(
        &mut self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
    ) -> Result<(), scarab_forge::RegistryError> {
        let key = (repo.owner.clone(), repo.name.clone());
        if self
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id)
        {
            self.forge_repo_unreachable.remove(&key);
        }
        Ok(())
    }

    fn repos_of(
        &self,
        connection_id: &str,
    ) -> Result<Vec<scarab_forge::RepoRef>, scarab_forge::RegistryError> {
        let mut out: Vec<_> = self
            .forge_repos
            .iter()
            .filter(|(_, (c, _, _))| c == connection_id)
            .map(|((owner, name), _)| scarab_forge::RepoRef {
                owner: owner.clone(),
                name: name.clone(),
            })
            .collect();
        out.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
        Ok(out)
    }

    fn admin_read_repo_ids(
        &self,
        connection_id: &str,
        limit: usize,
    ) -> Vec<(scarab_forge::RepoRef, u64)> {
        let mut out: Vec<_> = self
            .forge_repos
            .iter()
            .filter(|(key, (c, _, _))| {
                c == connection_id && !self.forge_repo_unreachable.contains_key(*key)
            })
            .filter_map(|(key, _)| {
                let (id, by_admin) = self.forge_repo_ids.get(key)?;
                by_admin.then(|| {
                    (
                        scarab_forge::RepoRef {
                            owner: key.0.clone(),
                            name: key.1.clone(),
                        },
                        *id,
                    )
                })
            })
            .collect();
        out.sort_by(|(a, _), (b, _)| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
        out.truncate(limit);
        out
    }

    fn resolve(
        &self,
        repo: &scarab_forge::RepoRef,
        now: i64,
    ) -> Result<Option<scarab_forge::ResolvedRepo>, scarab_forge::RegistryError> {
        let hook = self
            .forge_repo_hooks
            .get(&(repo.owner.clone(), repo.name.clone()))
            .copied();
        Ok(self
            .forge_repos
            .get(&(repo.owner.clone(), repo.name.clone()))
            .and_then(|(conn_id, org, project)| {
                self.forge_connections
                    .get(conn_id)
                    .map(|c| scarab_forge::ResolvedRepo {
                        connection: c.clone(),
                        org: org.clone(),
                        project: project.clone(),
                        unreachable_since: self
                            .forge_repo_unreachable
                            .get(&(repo.owner.clone(), repo.name.clone()))
                            .copied(),
                        hook: hook.map(|(hook, _)| hook),
                        hook_moved_age_ms: hook
                            .filter(|(hook, _)| *hook == scarab_forge::RepoHook::Own)
                            .and_then(|(_, at)| at)
                            .map(|at| now.saturating_sub(at)),
                        forge_repo_id: self
                            .forge_repo_ids
                            .get(&(repo.owner.clone(), repo.name.clone()))
                            .map(|(id, _)| *id),
                        forge_repo_id_by_admin: self
                            .forge_repo_ids
                            .get(&(repo.owner.clone(), repo.name.clone()))
                            .is_some_and(|(_, by_admin)| *by_admin),
                        // No in-memory Repair sets the marks.
                        forge_repo_id_unproven: false,
                        reach_unproven_from: None,
                    })
            }))
    }

    fn begin_delivery_try(
        &mut self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        lease_ms: i64,
        now: i64,
    ) -> Result<scarab_forge::DeliveryTry, scarab_forge::RegistryError> {
        self.delivery_tokens += 1;
        let token = format!("try-{}", self.delivery_tokens);
        let key = (forge.as_str().to_string(), delivery_id.to_string());
        let Some(row) = self.webhook_deliveries.get_mut(&key) else {
            self.webhook_deliveries.insert(
                key,
                DeliveryRow {
                    at: now,
                    unfinished: true,
                    pins: None,
                    try_until: Some(now.saturating_add(lease_ms)),
                    try_token: Some(token.clone()),
                },
            );
            return Ok(scarab_forge::DeliveryTry::First { at: now, token });
        };
        if !row.unfinished {
            return Ok(scarab_forge::DeliveryTry::Finished);
        }
        if row.try_until.is_some_and(|until| until >= now) {
            return Ok(scarab_forge::DeliveryTry::Held);
        }
        row.try_until = Some(now.saturating_add(lease_ms));
        row.try_token = Some(token.clone());
        Ok(scarab_forge::DeliveryTry::Again {
            at: row.at,
            pins: row.pins.clone(),
            token,
        })
    }

    fn delivery_record(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        now: i64,
    ) -> Option<scarab_forge::DeliveryRecord> {
        let key = (forge.as_str().to_string(), delivery_id.to_string());
        self.webhook_deliveries
            .get(&key)
            .map(|row| scarab_forge::DeliveryRecord {
                age_ms: now.saturating_sub(row.at),
                finished: !row.unfinished,
            })
    }

    fn pin_delivery(
        &mut self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        pins: &scarab_forge::DeliveryPins,
    ) -> Result<scarab_forge::DeliveryPins, scarab_forge::RegistryError> {
        let key = (forge.as_str().to_string(), delivery_id.to_string());
        Ok(match self.webhook_deliveries.get_mut(&key) {
            Some(row) => row.pins.get_or_insert_with(|| pins.clone()).clone(),
            None => pins.clone(),
        })
    }

    fn end_delivery_try(
        &mut self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        token: &str,
        finished: bool,
    ) -> Result<(), scarab_forge::RegistryError> {
        let key = (forge.as_str().to_string(), delivery_id.to_string());
        if let Some(row) = self.webhook_deliveries.get_mut(&key) {
            // Only the lease holder ends the try (ADR-0083 §7).
            if row.try_token.as_deref() == Some(token) {
                row.try_until = None;
                row.try_token = None;
                row.unfinished = row.unfinished && !finished;
            }
        }
        Ok(())
    }

    fn last_delivery_at(
        &mut self,
        forge: scarab_forge::ForgeKind,
        ids: &scarab_forge::DeliveryIds,
    ) -> Result<Option<i64>, scarab_forge::RegistryError> {
        Ok(self
            .webhook_deliveries
            .iter()
            .filter(|((f, id), _)| f == forge.as_str() && ids.contains(id))
            .map(|(_, row)| row.at)
            .max())
    }

    /// What the registry has of `declared` and of what an earlier block
    /// declared.
    fn plan_declared(
        &self,
        declared: &[scarab_forge::DeclaredConnection],
    ) -> scarab_forge::DeclaredPlan {
        let mut registered: Vec<scarab_forge::RegisteredConnection> = self
            .forge_connections
            .values()
            .map(|c| scarab_forge::RegisteredConnection {
                connection: c.clone(),
                owned_by_config: self.forge_config_owned.contains(&c.id),
                bound: self
                    .forge_repos
                    .iter()
                    .filter(|(_, (conn, _, _))| conn == &c.id)
                    .map(|((owner, name), (_, org, _))| {
                        let (owner, name) = (owner.clone(), name.clone());
                        (scarab_forge::RepoRef { owner, name }, org.clone())
                    })
                    .collect(),
            })
            .collect();
        registered.sort_by(|a, b| a.connection.id.cmp(&b.connection.id));
        scarab_forge::DeclaredPlan::new(declared, &registered)
    }

    fn apply_declared(
        &mut self,
        declared: &[scarab_forge::DeclaredConnection],
    ) -> Result<
        Result<scarab_forge::DeclaredApplied, scarab_forge::NotApplied>,
        scarab_forge::RegistryError,
    > {
        let plan = self.plan_declared(declared);
        if !plan.refused.is_empty() {
            return Ok(Err(scarab_forge::NotApplied::Refused(plan.refused)));
        }
        for id in &plan.rehosted {
            self.forget_repo_forge_state(id)?;
        }
        for id in &plan.released {
            self.forge_config_owned.remove(id);
        }
        let mut done = scarab_forge::DeclaredApplied {
            plan,
            ..Default::default()
        };
        for d in declared {
            self.put_connection(&d.row())?;
            self.forge_config_owned.insert(d.id.clone());
            for repo in &d.repos {
                let answer = self.upsert_repo_binding(&d.id, repo, &repo.owner, &repo.name);
                done.note_bind(repo, answer)?;
            }
        }
        Ok(Ok(done))
    }

    fn record_org(&mut self, org: &str) -> Result<(), scarab_forge::RegistryError> {
        if !org.is_empty() && !scarab_forge::is_reserved_org(org) {
            self.orgs.insert(org.to_string());
        }
        Ok(())
    }

    /// The orgs [`record_org`](Self::record_org) recorded.
    fn recorded_orgs(&self) -> Vec<String> {
        self.orgs.iter().cloned().collect()
    }

    fn config_owned_connection_ids(&mut self) -> Result<Vec<String>, scarab_forge::RegistryError> {
        let mut out: Vec<String> = self.forge_config_owned.iter().cloned().collect();
        out.sort();
        Ok(out)
    }
}

#[async_trait]
impl scarab_forge::ForgeConnectionStore for InMemoryDb {
    async fn put_connection(
        &self,
        conn: &scarab_forge::ForgeConnection,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.state().put_connection(conn)
    }

    async fn get_connection(
        &self,
        id: &str,
    ) -> Result<Option<scarab_forge::ForgeConnection>, scarab_forge::RegistryError> {
        self.state().get_connection(id)
    }

    async fn settled_base_url(
        &self,
        id: &str,
    ) -> Result<Option<String>, scarab_forge::RegistryError> {
        Ok(self.state().get_connection(id)?.map(|c| c.base_url))
    }

    async fn list_connections(
        &self,
    ) -> Result<Vec<scarab_forge::ForgeConnection>, scarab_forge::RegistryError> {
        self.state().list_connections()
    }

    /// Roles are another fake's, so none end here; Postgres does that.
    async fn delete_connection(
        &self,
        id: &str,
        _change: scarab_forge::ConnectionChange<'_>,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.state().delete_connection(id)
    }

    async fn upsert_repo_binding(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        org: &str,
        project: &str,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.state()
            .upsert_repo_binding(connection_id, repo, org, project)
    }

    async fn unbind_repo(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.state().unbind_repo(connection_id, repo)
    }

    async fn mark_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        at: i64,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.state().mark_repo_unreachable(connection_id, repo, at)
    }

    async fn clear_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.state().clear_repo_unreachable(connection_id, repo)
    }

    async fn repos_of(
        &self,
        connection_id: &str,
    ) -> Result<Vec<scarab_forge::RepoRef>, scarab_forge::RegistryError> {
        self.state().repos_of(connection_id)
    }

    async fn admin_read_repo_ids(
        &self,
        connection_id: &str,
        limit: usize,
    ) -> Result<Vec<(scarab_forge::RepoRef, u64)>, scarab_forge::RegistryError> {
        Ok(self.state().admin_read_repo_ids(connection_id, limit))
    }

    async fn set_repo_hook(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        hook: scarab_forge::RepoHook,
    ) -> Result<(), scarab_forge::RegistryError> {
        let now = self.store_now();
        self.state().set_repo_hook(connection_id, repo, hook, now)
    }

    async fn repo_hooks(
        &self,
        connection_id: &str,
    ) -> Result<
        Vec<(scarab_forge::RepoRef, Option<scarab_forge::RepoHook>)>,
        scarab_forge::RegistryError,
    > {
        self.state().repo_hooks(connection_id)
    }

    async fn record_repo_forge_id(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        forge_repo_id: u64,
        read: scarab_forge::ForgeIdRead,
    ) -> Result<Option<u64>, scarab_forge::RegistryError> {
        Ok(self
            .state()
            .record_repo_forge_id(connection_id, repo, forge_repo_id, read))
    }

    async fn prove_repo_forge_id(
        &self,
        _connection_id: &str,
        _repo: &scarab_forge::RepoRef,
        _forge_repo_id: u64,
    ) -> Result<bool, scarab_forge::RegistryError> {
        // No in-memory Repair sets the mark, so none is cleared.
        Ok(false)
    }

    async fn repos_with_forge_id(
        &self,
        kind: scarab_forge::ForgeKind,
        forge_repo_id: u64,
    ) -> Result<Vec<scarab_forge::RepoRef>, scarab_forge::RegistryError> {
        Ok(self.state().repos_with_forge_id(kind, forge_repo_id))
    }

    async fn resolve(
        &self,
        repo: &scarab_forge::RepoRef,
    ) -> Result<Option<scarab_forge::ResolvedRepo>, scarab_forge::RegistryError> {
        let now = self.store_now();
        self.state().resolve(repo, now)
    }

    async fn begin_delivery_try(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        lease_ms: i64,
    ) -> Result<scarab_forge::DeliveryTry, scarab_forge::RegistryError> {
        self.interleave_point("begin_delivery_try").await;
        let now = self.store_now();
        self.state()
            .begin_delivery_try(forge, delivery_id, lease_ms, now)
    }

    async fn delivery_record(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
    ) -> Result<Option<scarab_forge::DeliveryRecord>, scarab_forge::RegistryError> {
        let now = self.store_now();
        Ok(self.state().delivery_record(forge, delivery_id, now))
    }

    async fn pin_delivery(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        pins: &scarab_forge::DeliveryPins,
    ) -> Result<scarab_forge::DeliveryPins, scarab_forge::RegistryError> {
        self.state().pin_delivery(forge, delivery_id, pins)
    }

    async fn end_delivery_try(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        token: &str,
        finished: bool,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.state()
            .end_delivery_try(forge, delivery_id, token, finished)
    }

    async fn last_delivery_at(
        &self,
        forge: scarab_forge::ForgeKind,
        ids: &scarab_forge::DeliveryIds,
    ) -> Result<Option<i64>, scarab_forge::RegistryError> {
        self.state().last_delivery_at(forge, ids)
    }

    async fn record_org(&self, org: &str) -> Result<(), scarab_forge::RegistryError> {
        self.state().record_org(org)
    }

    async fn list_orgs(&self) -> Result<Vec<String>, scarab_forge::RegistryError> {
        let mut orgs = scarab_forge::derived_orgs(self).await?;
        orgs.extend(self.state().recorded_orgs());
        Ok(orgs.into_iter().collect())
    }

    async fn config_owned_connection_ids(
        &self,
    ) -> Result<Vec<String>, scarab_forge::RegistryError> {
        self.state().config_owned_connection_ids()
    }
}

/// Mirrors Postgres: the whole block under one hold of the state.
#[async_trait]
impl scarab_forge::DeclaredConnectionStore for InMemoryDb {
    async fn plan_declared(
        &self,
        declared: &[scarab_forge::DeclaredConnection],
    ) -> Result<scarab_forge::DeclaredPlan, scarab_forge::RegistryError> {
        Ok(self.state().plan_declared(declared))
    }

    async fn apply_declared(
        &self,
        declared: &[scarab_forge::DeclaredConnection],
        secrets: &dyn scarab_forge::WebhookSecretStore,
    ) -> Result<
        Result<scarab_forge::DeclaredApplied, scarab_forge::NotApplied>,
        scarab_forge::RegistryError,
    > {
        // The state cannot be held over the await; a test applies one block
        // at a time here.
        let plan = self.state().plan_declared(declared);
        if plan.refused.is_empty() {
            for id in plan.rehosted {
                if let Err(message) = secrets.delete_webhook_secret(&id).await {
                    return Ok(Err(scarab_forge::NotApplied::OldSecret { id, message }));
                }
            }
        }
        self.state().apply_declared(declared)
    }
}
