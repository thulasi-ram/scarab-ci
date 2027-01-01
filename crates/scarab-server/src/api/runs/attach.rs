//! A terminal on a Step: attach to its running container, and the debug Pod
//! started from its inputs.

use std::future::Future;

use axum::body::Bytes;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use futures::stream::StreamExt;
use futures::SinkExt;
use scarab_engine::{Db, DbError, ExecError, RunId, StepId, StepRun, StepStatus};
use scarab_identity::Action;

use crate::auth::authorize_scoped_caller;
use crate::auth::still_allowed::until_refused;
use crate::base::error::ApiError;
use crate::base::run_facts::run_scope;
use crate::state::AppState;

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

/// Pump bytes both ways between a WebSocket and an attached step shell until
/// either end closes, or the person is `refused` the shell they hold.
/// `_process` in the `AttachIo` keeps the Pod exec alive for the lifetime of
/// this task.
async fn bridge_attach(
    socket: WebSocket,
    io: scarab_executor_k8s::AttachIo,
    refused: impl Future<Output = ()>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut ws_tx, mut ws_rx) = socket.split();
    let scarab_executor_k8s::AttachIo {
        mut output,
        mut input,
        _process,
    } = io;
    let mut buf = [0u8; 8192];
    tokio::pin!(refused);
    loop {
        tokio::select! {
            () = &mut refused => {
                let why = "\r\nclosed: you may not hold this shell any more\r\n";
                let _ = ws_tx.send(Message::Text(why.into())).await;
                let _ = ws_tx.send(Message::Close(None)).await;
                break;
            }
            read = output.read(&mut buf) => match read {
                Ok(0) | Err(_) => break, // shell exited or stream error
                Ok(n) => {
                    if ws_tx.send(Message::Binary(Bytes::copy_from_slice(&buf[..n]))).await.is_err() {
                        break;
                    }
                }
            },
            msg = ws_rx.next() => match msg {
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
    // Hold the exec process until the pump ends.
    drop(_process);
}

/// WebSocket: reproduce a **finished** step in a fresh ephemeral Pod — its
/// image, its output workspace snapshot re-materialized at `/workspace` —
/// running `sleep` so the operator can shell in and debug. The
/// live-attach surface needs a still-running step; this one works after the fact.
/// Gated behind `Administer`; the debug Pod is TTL-bounded and torn down when
/// the socket closes, as it does when the person loses access. Disabled (404)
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
    let refused = until_refused(st.clone(), caller, Action::Administer, scope);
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
    let snapshot = db.step_output(run, step).await?;
    Ok((sr, spec.image, spec.resources, snapshot, spec.org))
}

/// The subprotocol the debug shell's WebSocket speaks. The server selects it,
/// never the CSRF entry, so the token is not echoed back.
pub const WS_PROTOCOL: &str = "scarab.v1";

#[cfg(test)]
mod debug_pod_tests {
    use super::{debug_pod_plan, shell_failed, ApiError, ExecError, StepRun};
    use scarab_engine::stores::*;
    use scarab_engine::{RunId, StepId, StepSpec, Timestamp};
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
}
