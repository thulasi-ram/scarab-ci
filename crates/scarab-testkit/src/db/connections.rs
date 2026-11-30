//! The InMemoryDb's `ForgeConnectionStore` impl.

use async_trait::async_trait;

use super::state::{DeliveryRow, InMemoryDb};

#[async_trait]
impl scarab_forge::ForgeConnectionStore for InMemoryDb {
    async fn put_connection(
        &self,
        conn: &scarab_forge::ForgeConnection,
    ) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        // Mirrors Postgres: a known account id and login survive a writer
        // that does not know them.
        let mut conn = conn.clone();
        if let Some(prev) = st.forge_connections.get(&conn.id) {
            if conn.account_id.is_none() {
                conn.account_id = prev.account_id;
            }
            if conn.account_login.is_none() {
                conn.account_login = prev.account_login.clone();
            }
        }
        if let Some(org) = &conn.org {
            st.orgs.insert(org.clone());
        }
        st.forge_connections.insert(conn.id.clone(), conn);
        Ok(())
    }

    async fn get_connection(
        &self,
        id: &str,
    ) -> Result<Option<scarab_forge::ForgeConnection>, scarab_forge::RegistryError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .forge_connections
            .get(id)
            .cloned())
    }

    async fn list_connections(
        &self,
    ) -> Result<Vec<scarab_forge::ForgeConnection>, scarab_forge::RegistryError> {
        let mut out: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .forge_connections
            .values()
            .cloned()
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    async fn delete_connection(&self, id: &str) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        st.forge_connections.remove(id);
        st.forge_repos.retain(|_, (conn, _, _)| conn != id);
        let bound: std::collections::HashSet<(String, String)> =
            st.forge_repos.keys().cloned().collect();
        st.forge_repo_unreachable.retain(|k, _| bound.contains(k));
        st.forge_config_owned.remove(id);
        Ok(())
    }

    async fn upsert_repo_binding(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        org: &str,
        project: &str,
    ) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        let key = (repo.owner.clone(), repo.name.clone());
        // Mirrors Postgres: an assigned connection binds only its Org's repos,
        // checked under the same hold as the write.
        if let Some(conn_org) = st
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
        // Mirrors the Postgres guard (git-bug 19b0a45): a re-bind moves the
        // repo only off a connection that does not serve its owner (an
        // unassigned one, or another Org's), never off its own Org's.
        if let Some((holder, _, _)) = st.forge_repos.get(&key) {
            let holder_assigned = st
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
        st.forge_repo_unreachable.remove(&key);
        st.forge_repos.insert(
            key,
            (
                connection_id.to_string(),
                org.to_string(),
                project.to_string(),
            ),
        );
        Ok(())
    }

    async fn unbind_repo(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
    ) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        let key = (repo.owner.clone(), repo.name.clone());
        if st
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id)
        {
            st.forge_repos.remove(&key);
            st.forge_repo_unreachable.remove(&key);
        }
        Ok(())
    }

    async fn mark_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
        at: i64,
    ) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        let key = (repo.owner.clone(), repo.name.clone());
        if st
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id)
        {
            st.forge_repo_unreachable.entry(key).or_insert(at);
        }
        Ok(())
    }

    async fn clear_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &scarab_forge::RepoRef,
    ) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        let key = (repo.owner.clone(), repo.name.clone());
        if st
            .forge_repos
            .get(&key)
            .is_some_and(|(c, _, _)| c == connection_id)
        {
            st.forge_repo_unreachable.remove(&key);
        }
        Ok(())
    }

    async fn repos_of(
        &self,
        connection_id: &str,
    ) -> Result<Vec<scarab_forge::RepoRef>, scarab_forge::RegistryError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<_> = st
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

    async fn resolve(
        &self,
        repo: &scarab_forge::RepoRef,
    ) -> Result<Option<scarab_forge::ResolvedRepo>, scarab_forge::RegistryError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .forge_repos
            .get(&(repo.owner.clone(), repo.name.clone()))
            .and_then(|(conn_id, org, project)| {
                st.forge_connections
                    .get(conn_id)
                    .map(|c| scarab_forge::ResolvedRepo {
                        connection: c.clone(),
                        org: org.clone(),
                        project: project.clone(),
                        unreachable_since: st
                            .forge_repo_unreachable
                            .get(&(repo.owner.clone(), repo.name.clone()))
                            .copied(),
                    })
            }))
    }

    async fn begin_delivery_try(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        lease_ms: i64,
    ) -> Result<scarab_forge::DeliveryTry, scarab_forge::RegistryError> {
        self.interleave_point("begin_delivery_try").await;
        let now = self.store_now();
        let mut st = self.state.lock().unwrap();
        st.delivery_tokens += 1;
        let token = format!("try-{}", st.delivery_tokens);
        let key = (forge.as_str().to_string(), delivery_id.to_string());
        let Some(row) = st.webhook_deliveries.get_mut(&key) else {
            st.webhook_deliveries.insert(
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

    async fn pin_delivery(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        pins: &scarab_forge::DeliveryPins,
    ) -> Result<scarab_forge::DeliveryPins, scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        let key = (forge.as_str().to_string(), delivery_id.to_string());
        Ok(match st.webhook_deliveries.get_mut(&key) {
            Some(row) => row.pins.get_or_insert_with(|| pins.clone()).clone(),
            None => pins.clone(),
        })
    }

    async fn end_delivery_try(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
        token: &str,
        finished: bool,
    ) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        let key = (forge.as_str().to_string(), delivery_id.to_string());
        if let Some(row) = st.webhook_deliveries.get_mut(&key) {
            // Only the lease holder ends the try (ADR-0083 §7).
            if row.try_token.as_deref() == Some(token) {
                row.try_until = None;
                row.try_token = None;
                row.unfinished = row.unfinished && !finished;
            }
        }
        Ok(())
    }

    async fn last_delivery_at(
        &self,
        forge: scarab_forge::ForgeKind,
    ) -> Result<Option<i64>, scarab_forge::RegistryError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .webhook_deliveries
            .iter()
            .filter(|((f, _), _)| f == forge.as_str())
            .map(|(_, row)| row.at)
            .max())
    }

    /// The single-owner marker (ADR-0060 part D), mirroring the Postgres
    /// `owned_by_config` column so ownership behaviour is testable hermetically.
    async fn set_connection_owned_by_config(
        &self,
        id: &str,
        owned: bool,
    ) -> Result<(), scarab_forge::RegistryError> {
        let mut st = self.state.lock().unwrap();
        // Mirrors `UPDATE … WHERE id = $1`: marking an absent connection is a
        // no-op, not an insert.
        if st.forge_connections.contains_key(id) {
            if owned {
                st.forge_config_owned.insert(id.to_string());
            } else {
                st.forge_config_owned.remove(id);
            }
        }
        Ok(())
    }

    async fn record_org(&self, org: &str) -> Result<(), scarab_forge::RegistryError> {
        if !org.is_empty() && !scarab_forge::is_reserved_org(org) {
            self.state.lock().unwrap().orgs.insert(org.to_string());
        }
        Ok(())
    }

    async fn list_orgs(&self) -> Result<Vec<String>, scarab_forge::RegistryError> {
        let mut orgs = scarab_forge::derived_orgs(self).await?;
        orgs.extend(self.state.lock().unwrap().orgs.iter().cloned());
        Ok(orgs.into_iter().collect())
    }

    async fn config_owned_connection_ids(
        &self,
    ) -> Result<Vec<String>, scarab_forge::RegistryError> {
        let mut out: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .forge_config_owned
            .iter()
            .cloned()
            .collect();
        out.sort();
        Ok(out)
    }
}
