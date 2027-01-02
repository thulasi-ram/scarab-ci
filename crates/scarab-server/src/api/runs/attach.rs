//! A terminal on a Step: attach to its running container, and the debug Pod
//! started from its inputs.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use futures::stream::StreamExt;
use futures::{Sink, SinkExt, Stream};
use scarab_engine::{Db, DbError, ExecError, RunId, StepId, StepRun, StepStatus};
use scarab_identity::Action;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::auth::authorize_scoped_caller;
use crate::auth::still_allowed::until_refused;
use crate::base::error::ApiError;
use crate::base::run_facts::run_scope;
use crate::state::AppState;

/// Open a debug shell in a running step's Pod
///
/// WebSocket: an interactive debug shell into a **running** step's Pod (the
/// debug surface). Gated behind `Administer` — exec is the most privileged
/// surface. Only a running step has a live Pod (they are `restartPolicy: Never`
/// and gone once done), so a terminal/pending step is refused. Bridges the
/// Pod's TTY to the socket: client text/binary → shell stdin, shell output →
/// client, until the person may no longer hold it: that is checked again while
/// the shell is open. Disabled (404) unless an attacher is wired (k8s executor only).
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/attach",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 101, description = "WebSocket upgrade — interactive TTY into the running step's Pod"),
        (status = 400, description = "step is not running (no live Pod)"),
        (status = 404, description = "no such run/step, or attach disabled")
    )
)]
pub(crate) async fn attach_step(
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, scope.as_ref()).await?;
    let refused = until_refused(st.clone(), caller, Action::Administer, scope);
    // After the role check: a request that is no upgrade is refused for its
    // role first, like every other read of a Run.
    let ws = match ws {
        Ok(ws) => ws,
        Err(not_an_upgrade) => return Ok(not_an_upgrade.into_response()),
    };
    let attacher = st.attacher.as_ref().ok_or(ApiError::NotFound)?.clone();
    let step_id = StepId(step);
    let sr = st
        .db
        .steps_of_run(&run)
        .await?
        .into_iter()
        .find(|s| s.step == step_id)
        .ok_or(ApiError::NotFound)?;
    if sr.status != StepStatus::Running {
        return Err(ApiError::BadRequest(
            "step is not running — a debug shell needs a live Pod".into(),
        ));
    }
    let io = attacher
        .attach(&sr)
        .await
        .map_err(|e| ApiError::BadRequest(shell_failed(&sr, "attach failed", &e)))?;
    Ok(ws
        .protocols([WS_PROTOCOL])
        .on_upgrade(move |socket| bridge_attach(socket, io, refused)))
}

/// What the person who asked for a shell of `sr` is told of `e`: a refusal's
/// own words, else that `failed`, with the cluster's text in the log.
fn shell_failed(sr: &StepRun, failed: &str, e: &ExecError) -> String {
    tracing::warn!(run = %sr.run.0, step = %sr.step.0, error = %e, "a debug shell failed: {failed}");
    match e {
        ExecError::Refused(_) | ExecError::Held(_) => format!("{failed}: {e}"),
        ExecError::NotStartedInTime { secs, .. } => format!(
            "{failed}: its container did not start within {secs} seconds. The cluster may have \
             no room for it, or its image may still be pulled; try again later"
        ),
        _ => format!("{failed}. An operator finds the error in the server's log"),
    }
}

/// [`pump`] between a WebSocket and an attached step shell. `_process` in the
/// `AttachIo` keeps the Pod exec alive until it ends.
async fn bridge_attach(
    socket: WebSocket,
    io: scarab_executor_k8s::AttachIo,
    refused: impl Future<Output = ()>,
) {
    let (ws_tx, ws_rx) = socket.split();
    let scarab_executor_k8s::AttachIo {
        output,
        input,
        _process,
    } = io;
    pump(ws_tx, ws_rx, output, input, refused).await;
    drop(_process);
}

/// How long the client has to take the word that its shell is closed.
const CLOSING_WAIT: Duration = Duration::from_secs(5);

/// Carry bytes both ways between a client and a shell until either end closes,
/// or the person is `refused` the shell they hold. That ends it also while a
/// client that reads nothing, or a shell that does, holds up the bytes.
async fn pump<E>(
    mut to_client: impl Sink<Message> + Unpin,
    from_client: impl Stream<Item = Result<Message, E>> + Unpin,
    output: impl AsyncRead + Unpin,
    input: impl AsyncWrite + Unpin,
    refused: impl Future<Output = ()>,
) {
    tokio::select! {
        () = refused => {}
        () = carry(&mut to_client, from_client, output, input) => return,
    }
    let why = "\r\nclosed: you may not hold this shell any more\r\n";
    let closing = async {
        let _ = to_client.send(Message::Text(why.into())).await;
        let _ = to_client.send(Message::Close(None)).await;
    };
    let _ = tokio::time::timeout(CLOSING_WAIT, closing).await;
}

async fn carry<E>(
    to_client: &mut (impl Sink<Message> + Unpin),
    mut from_client: impl Stream<Item = Result<Message, E>> + Unpin,
    mut output: impl AsyncRead + Unpin,
    mut input: impl AsyncWrite + Unpin,
) {
    let mut buf = [0u8; 8192];
    loop {
        tokio::select! {
            read = output.read(&mut buf) => match read {
                Ok(0) | Err(_) => break, // shell exited or stream error
                Ok(n) => {
                    let bytes = Bytes::copy_from_slice(&buf[..n]);
                    if to_client.send(Message::Binary(bytes)).await.is_err() {
                        break;
                    }
                }
            },
            msg = from_client.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if input.write_all(t.as_bytes()).await.is_err() { break; }
                    let _ = input.flush().await;
                }
                Some(Ok(Message::Binary(b))) => {
                    if input.write_all(&b).await.is_err() { break; }
                    let _ = input.flush().await;
                }
                Some(Ok(Message::Close(_))) | None => break,
                _ => {} // ping/pong handled by axum
            },
        }
    }
}

/// Open a debug shell in a fresh Pod of a finished step
///
/// WebSocket: reproduce a **finished** step in a fresh ephemeral Pod — its
/// image, its output workspace snapshot re-materialized at `/workspace` —
/// running `sleep` so the operator can shell in and debug. The
/// live-attach surface needs a still-running step; this one works after the fact.
/// Gated behind `Administer`; the debug Pod is TTL-bounded and torn down when
/// the socket closes, as it does when the person loses access or an admin deletes the
/// step's stored output. Disabled (404)
/// unless a debug launcher is wired (k8s only).
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/debug-pod",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 101, description = "WebSocket upgrade — interactive TTY into a fresh reproduction Pod"),
        (status = 404, description = "no such run/step, no step spec, or debug-pod disabled"),
        (status = 409, description = "the step was inlined from a library version yanked in the run's org")
    )
)]
pub(crate) async fn debug_pod_step(
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
) -> Result<Response, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, scope.as_ref()).await?;
    // After the role check: a request that is no upgrade is refused for its
    // role first, like every other read of a Run.
    let ws = match ws {
        Ok(ws) => ws,
        Err(not_an_upgrade) => return Ok(not_an_upgrade.into_response()),
    };
    let launcher = st
        .debug_launcher
        .as_ref()
        .ok_or(ApiError::NotFound)?
        .clone();
    let step = StepId(step);
    let (sr, image, resources, snapshot, org) = debug_pod_plan(st.db.as_ref(), &run, &step).await?;
    // ADR-0076 §6: a debug Pod runs the Step's image, so a Step inlined from
    // a yanked library version gets none, as a launch would not.
    match crate::govern::libraries::stored_step_yank_refusal(
        st.db.as_ref(),
        st.libraries.as_deref(),
        &run,
        &step.0,
    )
    .await
    {
        Ok(None) => {}
        Ok(Some(refusal)) => {
            return Err(ApiError::Conflict(format!(
                "no debug Pod starts: {refusal}"
            )))
        }
        Err(e) => return Err(ApiError::Db(DbError::Other(e))),
    }
    let refused = until_refused(st.clone(), caller, Action::Administer, scope);
    let closed = until_output_closed(st.db.clone(), run, step);
    let refused = async move {
        tokio::select! { () = refused => {}, () = closed => {} }
    };
    Ok(ws
        .protocols([WS_PROTOCOL])
        .on_upgrade(move |mut socket| async move {
            let _ = socket
                .send(Message::Text(
                    "provisioning debug pod (re-materializing workspace)…\r\n".into(),
                ))
                .await;
            match launcher
                .launch_debug(
                    &sr,
                    &image,
                    &resources,
                    snapshot.as_deref(),
                    3600,
                    org.as_deref(),
                )
                .await
            {
                Ok(dp) => {
                    match launcher.attach_debug(&dp.name).await {
                        Ok(io) => {
                            let _ = socket.send(Message::Text("\r\n".into())).await;
                            bridge_attach(socket, io, refused).await;
                        }
                        Err(e) => {
                            let why = shell_failed(&sr, "attach failed", &e);
                            let _ = socket
                                .send(Message::Text(format!("{why}\r\n").into()))
                                .await;
                        }
                    }
                    // Throwaway: tear the reproduction Pod down when the shell ends.
                    if let Err(e) = launcher.teardown_debug(&dp.name).await {
                        tracing::warn!(pod = %dp.name, error = %e,
                            "the debug Pod could not be deleted; it ends at its time limit");
                    }
                }
                Err(e) => {
                    let why = shell_failed(&sr, "debug pod failed", &e);
                    let _ = socket
                        .send(Message::Text(format!("{why}\r\n").into()))
                        .await;
                }
            }
        }))
}

/// How often an open shell asks whether its files were deleted.
const CLOSED_ASKED_EVERY: Duration = Duration::from_secs(10);

/// Ends once an admin has had the stored output of `step` deleted: a debug Pod has a
/// copy of it. What the database does not answer says nothing, and it is asked again.
async fn until_output_closed(db: Arc<dyn Db>, run: RunId, step: StepId) {
    loop {
        let closed = super::browse::refuse_closed_output(db.as_ref(), &run, &step, None).await;
        if matches!(closed, Err(ApiError::Gone(_))) {
            return;
        }
        tokio::time::sleep(CLOSED_ASKED_EVERY).await;
    }
}

/// What a debug Pod reproduces of a finished step: the step, the image it ran
/// and its output snapshot. The image is the stored spec's, rendered the way
/// its launch rendered it (ADR-0041, ADR-0076): a stored image may hold
/// `${{ … }}`, which is a template, not an image.
async fn debug_pod_plan(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
) -> Result<
    (
        scarab_engine::StepRun,
        String,
        scarab_pipeline::Resources,
        Option<String>,
        Option<String>,
    ),
    ApiError,
> {
    let sr = db
        .steps_of_run(run)
        .await?
        .into_iter()
        .find(|s| &s.step == step)
        .ok_or(ApiError::NotFound)?;
    let spec = db
        .step_spec(run, step)
        .await?
        .ok_or_else(|| ApiError::BadRequest("no step spec — cannot reproduce this step".into()))?;
    let spec = scarab_engine::render::render_launch_spec(db, run, step, spec)
        .await?
        .map_err(|reason| {
            ApiError::BadRequest(format!("the step's image does not render: {reason}"))
        })?;
    super::browse::refuse_closed_output(db, run, step, None).await?;
    let snapshot = db.step_output(run, step).await?;
    Ok((sr, spec.image, spec.resources, snapshot, spec.org))
}

/// The subprotocol the debug shell's WebSocket speaks. The server selects it,
/// never the CSRF entry, so the token is not echoed back.
pub const WS_PROTOCOL: &str = "scarab.v1";

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_engine::stores::*;
    use scarab_engine::{StepSpec, Timestamp};
    use scarab_testkit::InMemoryDb;

    /// The debug Pod starts the image the Step launched with: its stored
    /// image is a template, rendered with the Run's parameters and the
    /// Step's coordinate. Before, it started the template text as an image.
    #[tokio::test]
    async fn the_debug_pod_runs_the_rendered_image() {
        let db = InMemoryDb::new();
        let run = RunId("r".into());
        let step = StepId("s".into());
        db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
        db.set_run_params(
            &run,
            &std::collections::BTreeMap::from([("tag".to_string(), serde_json::json!("1.36"))]),
        )
        .await
        .unwrap();
        let spec: StepSpec = serde_json::from_value(serde_json::json!({
            "image": "busybox:${{ inputs.tag }}-${{ matrix.os }}",
            "command": [],
            "env": [],
            "matrix_values": { "os": "linux" }
        }))
        .unwrap();
        db.create_step_run(&run, &step, Some(&spec), &[], Timestamp(0))
            .await
            .unwrap();
        let Ok((_, image, _, _, _)) = debug_pod_plan(&db, &run, &step).await else {
            panic!("the debug Pod plan failed");
        };
        assert_eq!(image, "busybox:1.36-linux");

        // A debug Pod starts with the Step's stored output.
        db.delete_run_files(&run, &[scarab_engine::RunFileKind::Logs]);
        assert!(debug_pod_plan(&db, &run, &step).await.is_ok());
        db.delete_run_files(&run, &[scarab_engine::RunFileKind::Outputs]);
        let closed = debug_pod_plan(&db, &run, &step).await;
        assert!(matches!(closed, Err(ApiError::Gone(_))));

        // An image that does not render is refused, not started as text.
        let bad = StepId("bad".into());
        let spec: StepSpec = serde_json::from_value(serde_json::json!({
            "image": "busybox:${{ inputs.missing }}",
            "command": [],
            "env": []
        }))
        .unwrap();
        db.create_step_run(&run, &bad, Some(&spec), &[], Timestamp(0))
            .await
            .unwrap();
        match debug_pod_plan(&db, &run, &bad).await {
            Err(ApiError::BadRequest(m)) => assert!(m.contains("does not render"), "{m}"),
            Err(_) => panic!("expected a bad request"),
            Ok((_, image, _, _, _)) => panic!("expected a refusal, got image {image}"),
        }
    }

    /// A shell opened before the stored output was deleted ends within seconds: its Pod
    /// has a copy. Kills: a shell that stays open for its hour; one that ends because the
    /// log was deleted.
    #[tokio::test(start_paused = true)]
    async fn a_debug_shell_ends_when_its_output_is_deleted() {
        let db = Arc::new(InMemoryDb::new());
        let (run, step) = (RunId("r".into()), StepId("s".into()));
        db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
        db.delete_run_files(&run, &[scarab_engine::RunFileKind::Logs]);
        let mut closed = tokio::spawn(until_output_closed(db.clone(), run.clone(), step));
        let minute = Duration::from_secs(60);
        assert!(tokio::time::timeout(minute, &mut closed).await.is_err());
        db.delete_run_files(&run, &[scarab_engine::RunFileKind::Outputs]);
        let ended = tokio::time::timeout(CLOSED_ASKED_EVERY * 2, closed).await;
        ended.expect("the shell ends").unwrap();
    }

    /// Kills: the cluster's text shown to the person who asked for a shell,
    /// and a slow start shown as an error only an operator can read.
    #[test]
    fn a_failed_shell_says_what_the_person_can_act_on() {
        let sr = StepRun {
            run: RunId("r".into()),
            step: StepId("s".into()),
            status: scarab_engine::StepStatus::Running,
            attempts: Vec::new(),
            needs: Vec::new(),
            gate_kind: None,
            check_lane: None,
            key: None,
        };
        let slow = ExecError::NotStartedInTime {
            unit: "container step in scarab-debug-s".into(),
            secs: 90,
        };
        let slow = shell_failed(&sr, "debug pod failed", &slow);
        assert!(slow.contains("did not start within 90 seconds"), "{slow}");
        assert!(!slow.contains("scarab-debug-s"), "{slow}");
        let raw = ExecError::Other("https://10.0.0.1: reset".into());
        let raw = shell_failed(&sr, "attach failed", &raw);
        assert!(
            raw.contains("server's log") && !raw.contains("10.0.0.1"),
            "{raw}"
        );
    }

    /// The shell prints, then the person loses access: once with a client that
    /// reads, once with one that stopped reading.
    /// Kills: a refusal that leaves the shell open, one that says nothing to
    /// the person, and one that waits for a client to read.
    #[tokio::test(start_paused = true)]
    async fn a_refused_shell_closes_also_when_the_client_reads_nothing() {
        for reads in [true, false] {
            let (to_client, mut client) = futures::channel::mpsc::channel::<Message>(0);
            let (_typed, from_client) = futures::channel::mpsc::channel::<Result<Message, ()>>(0);
            let (mut shell, held) = tokio::io::duplex(64);
            let (output, input) = tokio::io::split(held);
            let (refuse, refused) = tokio::sync::oneshot::channel::<()>();
            let refused = async { drop(refused.await) };
            let pumped = tokio::spawn(pump(to_client, from_client, output, input, refused));
            for _ in 0..3 {
                shell.write_all(b"$ ").await.unwrap();
                if reads {
                    let said = client.next().await.unwrap();
                    assert_eq!(said, Message::Binary(Bytes::from_static(b"$ ")));
                }
                tokio::task::yield_now().await;
            }
            assert!(!pumped.is_finished());

            refuse.send(()).unwrap();
            if reads {
                let Message::Text(why) = client.next().await.unwrap() else {
                    panic!("the person is not told why");
                };
                assert!(why.contains("closed:"), "{why}");
                assert_eq!(client.next().await, Some(Message::Close(None)));
            }
            let ended = tokio::time::timeout(Duration::from_secs(6), pumped).await;
            ended.expect("the shell stays open").unwrap();
            assert_eq!(shell.read(&mut [0; 8]).await.unwrap(), 0);
        }
    }
}
