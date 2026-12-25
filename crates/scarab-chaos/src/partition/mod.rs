//! Rank 3: Postgres cut off from the server replicas (`pg-servers`) or from
//! the Depot replicas (`pg-depot`) while a producer's drain is in flight, for
//! [`PG_CUT_SECS`], and P1, what the checker asks of the release after it.
//!
//! Every other invariant is judged as usual. P1 adds that the release rode
//! the cut out in the same processes.

pub mod toxi;

use std::collections::BTreeMap;
use std::time::Duration;

use k8s_openapi::api::core::v1::Pod;
use kube::api::Api as KubeApi;
use sqlx::Connection as _;

use self::toxi::{HealGuard, Toxi};
use crate::env::{fence_pack_rows, log, Stack};
use crate::fault::{Fault, PgCut, Trigger};
use crate::pods::{PodRecord, PodView, Views};
use crate::probes::pod_proxy;
use crate::scenario::{Kind, PG_CUT_SECS, SERVERS_PROXY};
use crate::servers::{scheduler_lease, server_pods, ServerPod};
use crate::time::now_ms;

/// How long after the cut every server must be ready and the scheduler lease
/// renewed.
pub const RECOVERY_SECS: u64 = 60;

/// The database through each proxy, as the recipe forwards it.
fn proxied_url(proxy: &str) -> Result<String, String> {
    let var = match proxy {
        SERVERS_PROXY => "SCARAB_CHAOS_SERVERS_DATABASE_URL",
        _ => "SCARAB_CHAOS_DEPOT_DATABASE_URL",
    };
    std::env::var(var).map_err(|_| format!("{var} is not set (run through `just test chaos`)"))
}

/// Cut `kind`'s proxy for [`PG_CUT_SECS`], end the cut, and wait for the
/// release to recover. `before`: the servers before the scenario's Runs. Returns
/// the fault, and a note for each server whose `/livez` could not always be
/// read. An error means the cut or its end did not happen as
/// planned; the proxies are cleared on every path out of here.
pub async fn cut_postgres(
    stack: &Stack,
    views: &Views,
    t: Trigger,
    kind: Kind,
    before: &[ServerPod],
    holds: &impl Fn(&PodView) -> bool,
) -> Result<(Fault, Vec<String>), String> {
    let proxy = kind
        .cut_proxy()
        .ok_or_else(|| format!("{} cuts nothing", kind.as_str()))?;
    let toxi = Toxi::from_env()?;
    let url = proxied_url(proxy)?;
    let pods: KubeApi<Pod> = KubeApi::namespaced(stack.kube.clone(), &stack.namespace);
    let mut witness = Witness::connect(&url).await?;
    let fence_rows = match &t.attempt {
        Some(a) => fence_pack_rows(&stack.pg, &t.run, &t.step, a).await,
        None => None,
    };
    let held = views
        .lock()
        .expect("views lock")
        .get(&t.pod_uid)
        .is_some_and(holds);

    let guard = HealGuard::arm(&toxi);
    let fired_at_ms = now_ms();
    toxi.cut(proxy).await?;
    log(&format!(
        "cut {proxy} for {PG_CUT_SECS} s; condition held: {held}; fence pack rows: {fence_rows:?}"
    ));
    let cut_ends_ms = fired_at_ms + PG_CUT_SECS as i64 * 1000;
    let during = async {
        // A renewal Postgres already had lands within this.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let lease_early = lease_expiry(stack).await?;
        let answered = witness.answers().await;
        tokio::time::sleep(until(cut_ends_ms)).await;
        Ok::<_, String>((lease_early, answered, lease_expiry(stack).await?))
    };
    let asked = async { Ok::<_, String>(ask_livez(stack, before, fired_at_ms, cut_ends_ms).await) };
    let ((lease_early, answered_during_cut, lease_late), livez) = tokio::try_join!(during, asked)?;

    toxi.heal(proxy).await?;
    let resumed_at_ms = now_ms();
    guard.disarm();
    log(&format!(
        "{proxy} passes again after {} ms",
        resumed_at_ms - fired_at_ms
    ));
    witness.wait_closed(&stack.pg).await?;
    Witness::connect(&url).await?;

    let recovered_ms = wait_recovered(stack, &pods, before.len(), lease_late, resumed_at_ms).await;
    let restarted_servers = restarted(before, &server_pods(&pods, &stack.release).await?);
    log(&format!(
        "recovered after {recovered_ms:?} ms; restarted servers: {restarted_servers:?}; \
         /livez answered 503: {:?}",
        livez.failed
    ));
    let fault = Fault {
        action: "cut-postgres".into(),
        pod: proxy.into(),
        trigger: Some(t),
        condition_held_at_fire: held,
        fence_pack_rows_at_fire: fence_rows,
        fired_at_ms,
        resumed_at_ms: Some(resumed_at_ms),
        pg_cut: Some(PgCut {
            proxy: proxy.into(),
            planned_secs: PG_CUT_SECS,
            answered_during_cut,
            lease_early,
            lease_late,
            recovered_ms,
            restarted_servers,
            livez_failed: livez.failed,
        }),
        ..Default::default()
    };
    Ok((fault, livez.notes))
}

/// How long from now until `at_ms`.
fn until(at_ms: i64) -> Duration {
    Duration::from_millis((at_ms - now_ms()).max(0) as u64)
}

/// How often each server is asked `/livez` during a cut, and how long one
/// answer may take.
const LIVEZ_EVERY: Duration = Duration::from_secs(5);

/// What the servers answered to `/livez` during a cut.
#[derive(Default)]
struct Livez {
    /// [`PgCut::livez_failed`].
    failed: Vec<String>,
    /// One line for each server some of whose answers are missing.
    notes: Vec<String>,
}

/// Ask each of `servers` for `/livez` from `from_ms` until `until_ms`. In chaos
/// mode the kubelet restarts a server only after 120 s of failures, so a cut
/// of [`PG_CUT_SECS`] cannot show one by a restart.
async fn ask_livez(stack: &Stack, servers: &[ServerPod], from_ms: i64, until_ms: i64) -> Livez {
    let each = servers.iter().map(|s| async move {
        let (mut failed, mut unread, mut asked) = (None, Vec::new(), 0);
        while now_ms() < until_ms {
            let next_ms = now_ms() + LIVEZ_EVERY.as_millis() as i64;
            let answer = pod_proxy::get(
                &stack.kube,
                &stack.namespace,
                &s.name,
                "/livez",
                None,
                until(next_ms.min(until_ms)),
            )
            .await;
            asked += 1;
            match livez_answer(answer) {
                Answer::Alive => {}
                Answer::Failed(why) => {
                    let at_secs = (now_ms() - from_ms) / 1000;
                    failed.get_or_insert(format!("{} {at_secs} s into the cut: {why}", s.name));
                }
                Answer::Unread(why) => unread.push(why),
            }
            tokio::time::sleep(until(next_ms.min(until_ms))).await;
        }
        let note = unread.last().map(|last| {
            format!(
                "/livez of {} was not read {} of {asked} times during the cut, last: {last}",
                s.name,
                unread.len()
            )
        });
        (failed, note)
    });
    let mut livez = Livez::default();
    for (failed, note) in futures::future::join_all(each).await {
        livez.failed.extend(failed);
        livez.notes.extend(note);
    }
    livez
}

#[derive(Debug, PartialEq)]
enum Answer {
    Alive,
    /// The server's own 503, with its reason.
    Failed(String),
    /// Nothing the server said.
    Unread(String),
}

/// Sort one answer of the Pod proxy. The API server answers 503 too when it
/// cannot reach the Pod: a `Status` object, or a line of text in some versions.
fn livez_answer(answer: Result<(u16, Vec<u8>), String>) -> Answer {
    let (status, body) = match answer {
        Ok(answer) => answer,
        Err(e) => return Answer::Unread(e),
    };
    let text = String::from_utf8_lossy(&body).trim().to_string();
    let from_api_server = serde_json::from_slice::<serde_json::Value>(&body)
        .is_ok_and(|v| v["kind"] == "Status")
        || text
            .to_lowercase()
            .contains("error trying to reach service");
    match status {
        200 => Answer::Alive,
        503 if !from_api_server => Answer::Failed(text),
        _ => Answer::Unread(format!("{status}: {text}")),
    }
}

/// A connection the harness opened through the proxy before the cut. It shows
/// that the cut held, and that its end closed what was open.
struct Witness {
    conn: sqlx::PgConnection,
    /// Its backend's process id in Postgres.
    backend: i32,
}

impl Witness {
    /// Up to 30 s: the port-forward restarts when a connection through it
    /// breaks.
    async fn connect(url: &str) -> Result<Self, String> {
        let mut last = String::new();
        for _ in 0..15 {
            match tokio::time::timeout(Duration::from_secs(5), Self::try_connect(url)).await {
                Ok(Ok(witness)) => return Ok(witness),
                Ok(Err(e)) => last = e.to_string(),
                Err(_) => last = "no answer in 5 s".into(),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Err(format!(
            "no connection to Postgres through toxiproxy: {last}"
        ))
    }

    async fn try_connect(url: &str) -> sqlx::Result<Self> {
        let mut conn = sqlx::PgConnection::connect(url).await?;
        let backend = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut conn)
            .await?;
        Ok(Self { conn, backend })
    }

    /// Whether a query gets an answer within 5 s.
    async fn answers(&mut self) -> bool {
        let query = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&mut self.conn);
        matches!(
            tokio::time::timeout(Duration::from_secs(5), query).await,
            Ok(Ok(_))
        )
    }

    /// Wait up to 10 s until its backend is gone, asked over `pg`, which is
    /// not proxied. toxiproxy that leaves it open leaves the release's
    /// connections open too, and what follows is not a partition that ended.
    async fn wait_closed(self, pg: &sqlx::PgPool) -> Result<(), String> {
        for _ in 0..20 {
            let open: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)")
                    .bind(self.backend)
                    .fetch_one(pg)
                    .await
                    .map_err(|e| format!("postgres: {e}"))?;
            if !open {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err("toxiproxy left a connection of the cut open when the cut ended".into())
    }
}

async fn lease_expiry(stack: &Stack) -> Result<Option<i64>, String> {
    Ok(scheduler_lease(&stack.pg, false)
        .await?
        .map(|lease| lease.expires_at))
}

/// Milliseconds from `since_ms` until `want` servers were ready and the
/// scheduler lease was renewed past `lease`. `None` when [`RECOVERY_SECS`] ran
/// out.
async fn wait_recovered(
    stack: &Stack,
    pods: &KubeApi<Pod>,
    want: usize,
    lease: Option<i64>,
    since_ms: i64,
) -> Option<i64> {
    loop {
        let ready = match server_pods(pods, &stack.release).await {
            Ok(list) => list.iter().filter(|p| p.ready).count(),
            Err(_) => 0,
        };
        let renewed = matches!(lease_expiry(stack).await, Ok(now) if now > lease);
        let waited = now_ms() - since_ms;
        if waited > RECOVERY_SECS as i64 * 1000 {
            return None;
        }
        if ready == want && renewed {
            return Some(waited);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// The servers of `before` that are gone or whose container restarted.
pub fn restarted(before: &[ServerPod], after: &[ServerPod]) -> Vec<String> {
    before
        .iter()
        .filter_map(|old| match after.iter().find(|p| p.uid == old.uid) {
            None => Some(format!("{} is gone", old.name)),
            Some(now) if now.restarts > old.restarts => Some(format!(
                "{} restarted: {} -> {}, last termination {}",
                old.name, old.restarts, now.restarts, now.last_termination
            )),
            Some(_) => None,
        })
        .collect()
}

/// Why `fault` did not cut Postgres off as `kind` names; empty when it did.
pub fn not_cut(kind: Kind, fault: &Fault) -> Vec<String> {
    if kind.cut_proxy().is_none() {
        return Vec::new();
    }
    let Some(cut) = &fault.pg_cut else {
        return vec!["no cut was recorded".into()];
    };
    let mut why = Vec::new();
    if cut.answered_during_cut {
        why.push(format!(
            "Postgres answered through {} during the cut",
            cut.proxy
        ));
    }
    let held_ms = fault.resumed_at_ms.map_or(0, |end| end - fault.fired_at_ms);
    if held_ms < cut.planned_secs as i64 * 1000 {
        why.push(format!(
            "the cut held {held_ms} ms of the planned {} s",
            cut.planned_secs
        ));
    }
    if kind == Kind::PgServers && cut.lease_late > cut.lease_early {
        why.push(
            "the scheduler lease was renewed during the cut, so a server still reached Postgres"
                .into(),
        );
    }
    why
}

/// P1 over a scenario's faults and Pod records: (cuts judged, what does not
/// hold). No server or Depot container restarted, no server answered `/livez`
/// with 503 during the cut, every server was ready and the scheduler lease
/// renewed within [`RECOVERY_SECS`] of the cut's end, and every Depot Pod
/// stayed ready: a Depot serves what it has without Postgres.
pub fn p1(faults: &[Fault], records: &[PodRecord]) -> (usize, Vec<String>) {
    let mut cuts = 0;
    let mut broken = Vec::new();
    for fault in faults {
        let Some(cut) = &fault.pg_cut else { continue };
        cuts += 1;
        broken.extend(cut.restarted_servers.iter().map(|s| format!("server {s}")));
        broken.extend(
            cut.livez_failed
                .iter()
                .map(|s| format!("/livez answered 503 on server {s}")),
        );
        if cut.recovered_ms.is_none() {
            broken.push(format!(
                "not every server was ready with the scheduler lease renewed {RECOVERY_SECS} s after the cut"
            ));
        }
        broken.extend(disturbed_depots(records, fault.fired_at_ms));
    }
    (cuts, broken)
}

/// What the watcher saw of each Depot Pod after `since_ms`: unready, gone, or
/// restarted. One line a Pod.
fn disturbed_depots(records: &[PodRecord], since_ms: i64) -> Vec<String> {
    let restarts = |p: &PodView| p.containers.iter().map(|c| c.restarts).sum::<i64>();
    let mut before: BTreeMap<&str, i64> = BTreeMap::new();
    let mut seen: BTreeMap<&str, String> = BTreeMap::new();
    for r in records.iter().filter(|r| r.pod.is_depot()) {
        let (uid, pod) = (r.pod.uid.as_str(), &r.pod);
        if r.at_ms < since_ms {
            before.insert(uid, restarts(pod));
            continue;
        }
        let what = if r.event == "deleted" || pod.deleting {
            "was deleted"
        } else if restarts(pod) > *before.entry(uid).or_insert(restarts(pod)) {
            "restarted"
        } else if !pod.ready {
            "went unready"
        } else {
            continue;
        };
        seen.entry(uid)
            .or_insert_with(|| format!("Depot {} {what}", pod.name));
    }
    seen.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(uid: &str, restarts: i64) -> ServerPod {
        ServerPod {
            name: format!("scarab-{uid}"),
            uid: uid.into(),
            container_id: None,
            restarts,
            ready: true,
            last_termination: serde_json::Value::Null,
        }
    }

    #[test]
    fn only_a_503_of_the_server_itself_fails_livez() {
        let said = |status, body: &str| livez_answer(Ok((status, body.as_bytes().to_vec())));
        assert_eq!(said(200, "ok"), Answer::Alive);
        let stalled = "the scheduler driver has made no progress for 91s";
        assert_eq!(said(503, stalled), Answer::Failed(stalled.into()));
        let status = r#"{"kind":"Status","code":503,"message":"no endpoints"}"#;
        for unread in [
            said(503, status),
            said(503, "Error trying to reach service: 'dial tcp: refused'"),
            said(502, ""),
            livez_answer(Err("no answer in 5 s".into())),
        ] {
            assert!(matches!(unread, Answer::Unread(_)), "{unread:?}");
        }
    }

    #[test]
    fn a_server_restarted_when_its_count_grew_or_its_pod_is_gone() {
        let before = [server("a", 1), server("b", 0), server("c", 0)];
        let after = [server("a", 1), server("b", 1), server("d", 0)];
        let found = restarted(&before, &after);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("scarab-b restarted: 0 -> 1"));
        assert_eq!(found[1], "scarab-c is gone");
    }
}
