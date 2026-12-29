//! Purge and revocation (I7, I8).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::stores::*;
use scarab_engine::{Db, Timestamp};
use scarab_forge::ForgePort;
use scarab_server::LogService;
use scarab_testkit::FakeForge;

use crate::logs::tail::{forge_spec, now_ms, running, stream, until, LiveLog, World};

// ---------------------------------------------------------------------------
// I7, I8: purge and revocation
// ---------------------------------------------------------------------------

/// I8 (2d78464): every minted token in the ledger is revoked, whichever
/// replica minted it, once. A mints T1; B re-drives with T2 and revokes T1
/// at once; C sees the attempt end and attempts T2 only (T1's generation
/// is marked revoked). A failed revocation is retried by the sweep, after
/// its backoff, before the ledger is purged. Kills: memory-only
/// revocation; purge before the revocation attempt; a revoked generation
/// revoked again.
#[tokio::test]
async fn every_minted_token_in_the_ledger_is_revoked_whichever_replica_minted_it() {
    let w = World::new().await;
    let (a, b, c) = (w.logs(), w.logs(), w.logs());
    let live = LiveLog::new(b"", true);
    w.stack(live.clone(), &a)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    w.stack(live.clone(), &b)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    let tokens: Vec<String> = live
        .launched
        .lock()
        .unwrap()
        .iter()
        .map(|s| {
            s.forge_token
                .as_ref()
                .unwrap()
                .credential
                .as_ref()
                .unwrap()
                .token
                .clone()
        })
        .collect();
    assert_eq!(w.forge.revoked(), vec![tokens[0].clone()], "B revoked T1");
    // C sees the end, with revocations failing.
    w.forge.fail_revocations(true);
    *live.poll_state.lock().unwrap() = ExecState::Succeeded;
    let stack_c = w.stack(live.clone(), &c);
    stack_c.poll(&ExecHandle("pod-build".into())).await.unwrap();
    assert_eq!(
        w.forge.revoke_tries(),
        vec![tokens[0].clone(), tokens[1].clone()],
        "T1 is not attempted again"
    );
    let ledger = w.db.log_unit_ledger(&stream()).await.unwrap().unwrap();
    assert!(ledger.unit.revoke_attempted_at.is_none());
    // The unit is due a purge (settled over an hour ago): the sweep tries
    // again first, and keeps the ledger while it fails.
    w.end_attempt().await;
    w.db.settle_log_units(Timestamp(0)).await.unwrap();
    let now = Timestamp(2 * 3_600_000);
    let pass =
        scarab_server::retention::ledger_sweep::sweep_ledgers(&c, w.forge.as_ref(), now).await;
    assert_eq!(pass.failed, 1);
    assert!(
        !w.db
            .log_unit_ledger(&stream())
            .await
            .unwrap()
            .unwrap()
            .unit
            .purged
    );
    w.forge.fail_revocations(false);
    // Inside its backoff: not tried again.
    let tries = w.forge.revoke_tries().len();
    scarab_server::retention::ledger_sweep::sweep_ledgers(
        &c,
        w.forge.as_ref(),
        Timestamp(now.0 + 1_000),
    )
    .await;
    assert_eq!(w.forge.revoke_tries().len(), tries);
    // After it: tried again, revoked, purged.
    let later = Timestamp(now.0 + scarab_engine::LEDGER_REVOKE_BACKOFF_MS);
    scarab_server::retention::ledger_sweep::sweep_ledgers(&c, w.forge.as_ref(), later).await;
    assert_eq!(
        w.forge.revoked(),
        vec![tokens[0].clone(), tokens[1].clone()]
    );
    assert!(
        w.db.log_unit_ledger(&stream())
            .await
            .unwrap()
            .unwrap()
            .unit
            .purged
    );
}

/// I8: a launch that fails revokes nothing at once (its token may be
/// mounted); the attempt's end does. Kills: a revoke on `Err`.
#[tokio::test]
async fn a_failed_launch_revokes_nothing_now() {
    let w = World::new().await;
    let logs = w.logs();
    let live = LiveLog::new(b"", true);
    let stack = w.stack(live.clone(), &logs);
    stack.launch(&running(), &forge_spec()).await.unwrap();
    live.launch_fails.store(true, Ordering::SeqCst);
    stack.launch(&running(), &forge_spec()).await.unwrap_err();
    assert!(
        w.forge.revoke_tries().is_empty(),
        "{:?}",
        w.forge.revoke_tries()
    );
}

/// The forge tokens the backend was handed, in launch order.
fn mounted_tokens(live: &LiveLog) -> Vec<String> {
    live.launched
        .lock()
        .unwrap()
        .iter()
        .filter_map(|s| s.forge_token.as_ref()?.credential.as_ref())
        .map(|c| c.token.clone())
        .collect()
}

/// N-1: replica B sees the Attempt end and revokes T1; replica A, which
/// no longer drives the Run, was still inside a launch of the same Attempt
/// and now records T2 and launches. T2 is revoked by a later end and by
/// the ledger sweep exactly once, and T1 is not revoked again. Kills: a
/// unit mark that a later generation leaves set (every later path skips
/// the unit, the purge deletes T2's generation, and T2 lives to its TTL).
#[tokio::test]
async fn a_token_recorded_after_the_attempt_end_was_seen_is_revoked_once() {
    let w = World::new().await;
    let (a, b) = (w.logs(), w.logs());
    let live = LiveLog::new(b"", true);
    let (stack_a, stack_b) = (w.stack(live.clone(), &a), w.stack(live.clone(), &b));
    stack_a.launch(&running(), &forge_spec()).await.unwrap();
    *live.poll_state.lock().unwrap() = ExecState::Succeeded;
    let h = ExecHandle("pod-build".into());
    stack_b.poll(&h).await.unwrap();
    w.end_attempt().await;
    let t1 = mounted_tokens(&live)[0].clone();
    assert_eq!(w.forge.revoked(), vec![t1.clone()]);
    // A's late launch.
    stack_a.launch(&running(), &forge_spec()).await.unwrap();
    let t2 = mounted_tokens(&live)[1].clone();
    assert_eq!(w.forge.revoked(), vec![t1.clone()], "T2 is mounted");
    // B sees the end again.
    stack_b.poll(&h).await.unwrap();
    assert_eq!(w.forge.revoked(), vec![t1.clone(), t2.clone()]);
    stack_b.poll(&h).await.unwrap();
    // The sweep purges the ledger and revokes nothing again.
    w.db.settle_log_units(Timestamp(0)).await.unwrap();
    let pass = scarab_server::retention::ledger_sweep::sweep_ledgers(
        &b,
        w.forge.as_ref(),
        Timestamp(2 * 3_600_000),
    )
    .await;
    assert_eq!(pass.purged, 1);
    assert_eq!(w.forge.revoked(), vec![t1, t2]);
}

/// N-1, the sweep alone: no later end is seen; the sweep finds the unit
/// unmarked and revokes T2 before it purges the ledger. Kills: a sweep
/// that trusts a mark set before T2's generation was written.
#[tokio::test]
async fn the_sweep_revokes_a_token_recorded_after_the_unit_was_marked() {
    let w = World::new().await;
    let (a, b) = (w.logs(), w.logs());
    let live = LiveLog::new(b"", true);
    let (stack_a, stack_b) = (w.stack(live.clone(), &a), w.stack(live.clone(), &b));
    stack_a.launch(&running(), &forge_spec()).await.unwrap();
    *live.poll_state.lock().unwrap() = ExecState::Succeeded;
    stack_b.poll(&ExecHandle("pod-build".into())).await.unwrap();
    w.end_attempt().await;
    stack_a.launch(&running(), &forge_spec()).await.unwrap();
    w.db.settle_log_units(Timestamp(0)).await.unwrap();
    scarab_server::retention::ledger_sweep::sweep_ledgers(
        &b,
        w.forge.as_ref(),
        Timestamp(2 * 3_600_000),
    )
    .await;
    assert_eq!(w.forge.revoked(), mounted_tokens(&live));
    assert!(
        w.db.log_unit_ledger(&stream())
            .await
            .unwrap()
            .unwrap()
            .unit
            .purged
    );
}

/// A forge that, while the ledger sweep revokes the unit's first token,
/// lets a late launch on another replica write the unit's next generation
/// (token `late`): after the sweep decided to purge and before it does.
struct LateLaunchDuringRevoke {
    forge: Arc<FakeForge>,
    late: Mutex<Option<Arc<LogService>>>,
}

#[async_trait]
impl ForgePort for LateLaunchDuringRevoke {
    async fn latest_commit(
        &self,
        r: &scarab_forge::RepoRef,
        x: &str,
    ) -> Result<scarab_forge::Commit, scarab_forge::ForgeError> {
        self.forge.latest_commit(r, x).await
    }
    async fn read_file_at_ref(
        &self,
        r: &scarab_forge::RepoRef,
        x: &str,
        p: &str,
    ) -> Result<Vec<u8>, scarab_forge::ForgeError> {
        self.forge.read_file_at_ref(r, x, p).await
    }
    async fn list_dir_at_ref(
        &self,
        r: &scarab_forge::RepoRef,
        x: &str,
        d: &str,
    ) -> Result<Vec<String>, scarab_forge::ForgeError> {
        self.forge.list_dir_at_ref(r, x, d).await
    }
    async fn list_refs(
        &self,
        r: &scarab_forge::RepoRef,
        q: Option<&str>,
    ) -> Result<Vec<scarab_forge::ForgeRef>, scarab_forge::ForgeError> {
        self.forge.list_refs(r, q).await
    }
    async fn register_webhook(
        &self,
        r: &scarab_forge::RepoRef,
        h: &scarab_forge::HookRegistration,
    ) -> Result<(), scarab_forge::ForgeError> {
        self.forge.register_webhook(r, h).await
    }
    async fn normalize_event(
        &self,
        raw: scarab_forge::WebhookDelivery,
    ) -> Result<scarab_forge::Event, scarab_forge::ForgeError> {
        self.forge.normalize_event(raw).await
    }
    async fn set_status(
        &self,
        r: &scarab_forge::RepoRef,
        c: &scarab_forge::Commit,
        s: scarab_forge::Status,
    ) -> Result<(), scarab_forge::ForgeError> {
        self.forge.set_status(r, c, s).await
    }
    async fn create_deployment(
        &self,
        r: &scarab_forge::RepoRef,
        e: &str,
    ) -> Result<(), scarab_forge::ForgeError> {
        self.forge.create_deployment(r, e).await
    }
    async fn post_comment(
        &self,
        r: &scarab_forge::RepoRef,
        i: u64,
        b: &str,
    ) -> Result<(), scarab_forge::ForgeError> {
        self.forge.post_comment(r, i, b).await
    }
    async fn get_permissions(
        &self,
        r: &scarab_forge::RepoRef,
        u: &str,
    ) -> Result<scarab_forge::Permissions, scarab_forge::ForgeError> {
        self.forge.get_permissions(r, u).await
    }
    async fn mint_checkout_credential(
        &self,
        r: &scarab_forge::RepoRef,
        read_only: bool,
    ) -> Result<scarab_forge::CheckoutCredential, scarab_forge::ForgeError> {
        self.forge.mint_checkout_credential(r, read_only).await
    }
    async fn revoke_credential(
        &self,
        r: &scarab_forge::RepoRef,
        token: &str,
    ) -> Result<(), scarab_forge::ForgeError> {
        let late = self.late.lock().unwrap().take();
        if let Some(logs) = late {
            let late_token = scarab_engine::MountedValue {
                kind: scarab_engine::MountedValueKind::ForgeToken,
                value: b"late".to_vec(),
                repo: Some(scarab_engine::MountedRepo {
                    owner: "acme".into(),
                    name: "web".into(),
                }),
                minted: Some(true),
                identity: None,
            };
            logs.record_launch_values(
                &stream(),
                Some("pod-build"),
                vec![late_token],
                Timestamp(now_ms()),
            )
            .await
            .unwrap();
        }
        self.forge.revoke_credential(r, token).await
    }
}

/// N-1, the purge: the sweep decides on generation 1 (T1 not revoked yet),
/// and while it revokes T1 a late launch writes generation 2. The purge is
/// refused (the unit is not at the generation it was decided on), so
/// generation 2 survives, and the next pass revokes its token and purges.
/// Kills: a purge that deletes a generation written after its decision.
#[tokio::test]
async fn a_generation_written_while_the_sweep_revokes_survives_the_purge() {
    let w = World::new().await;
    let (a, b) = (w.logs(), w.logs());
    let live = LiveLog::new(b"", true);
    w.stack(live.clone(), &a)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    let t1 = mounted_tokens(&live)[0].clone();
    w.end_attempt().await;
    w.db.settle_log_units(Timestamp(0)).await.unwrap();
    let forge = LateLaunchDuringRevoke {
        forge: w.forge.clone(),
        late: Mutex::new(Some(w.logs())),
    };
    let now = Timestamp(2 * 3_600_000);
    let pass = scarab_server::retention::ledger_sweep::sweep_ledgers(&b, &forge, now).await;
    assert_eq!(pass.purged, 0);
    assert_eq!(w.forge.revoked(), vec![t1.clone()]);
    let ledger = w.db.log_unit_ledger(&stream()).await.unwrap().unwrap();
    assert!(!ledger.unit.purged);
    assert_eq!(ledger.generations.len(), 2, "generation 2 survives");
    let pass = scarab_server::retention::ledger_sweep::sweep_ledgers(&b, &forge, now).await;
    assert_eq!(pass.purged, 1);
    assert_eq!(w.forge.revoked(), vec![t1, "late".to_string()]);
}

/// A layer under the forge layer refuses the launch before the ledger
/// layer records the token (here the secrets layer: a secret the scope
/// does not have). No ledger holds the token and no Pod mounts it, so it
/// is revoked at once. Kills: a refusal that returns and leaves the minted
/// token live to its TTL.
#[tokio::test]
async fn a_token_minted_for_a_launch_refused_before_the_ledger_is_revoked() {
    let w = World::new().await;
    let logs = w.logs();
    let live = LiveLog::new(b"", true);
    let stack = w.stack(live.clone(), &logs);
    let mut spec = forge_spec();
    spec.secrets = vec![scarab_pipeline::SecretRef::file("MISSING")];
    stack.launch(&running(), &spec).await.unwrap_err();
    assert!(
        live.launched.lock().unwrap().is_empty(),
        "the backend was not called"
    );
    assert_eq!(w.forge.revoked(), vec!["fake-token-acme-web-1".to_string()]);
}

/// The ledger sweep lets its lease go when it stops (a graceful shutdown),
/// so another replica sweeps on its next turn instead of after the lease's
/// six-minute TTL. Kills: a sweeper aborted while it holds the lease.
#[tokio::test]
async fn the_ledger_sweeper_lets_its_lease_go_when_it_stops() {
    let w = World::new().await;
    let lease = [scarab_server::retention::ledger_sweep::LEDGER_SWEEP_LEASE.to_string()];
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let handle = scarab_server::retention::ledger_sweep::spawn_ledger_sweeper(
        w.logs(),
        w.db.clone() as Arc<dyn Db>,
        w.forge.clone(),
        "replica-a".into(),
        async {
            let _ = stopped.await;
        },
    );
    until("the sweeper's lease", || async {
        !w.db.live_leases(&lease).await.unwrap().is_empty()
    })
    .await;
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the sweeper stops")
        .unwrap();
    assert!(w.db.live_leases(&lease).await.unwrap().is_empty());
    let next = w.db.lease(&lease[0], "replica-b", 60_000).await.unwrap();
    assert_eq!(next.owner, "replica-b");
}
