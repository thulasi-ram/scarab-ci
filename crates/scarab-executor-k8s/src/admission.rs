//! Reading the API server's refusals of a step Pod: which ones the author's
//! overlay caused, so they fail the step, and which ones stay launch errors.

use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, PostParams};
use scarab_engine::ExecError;

/// What the ResourceQuota admission plugin writes into its denial, as the
/// API server prefixes it: `pods "x" is forbidden: exceeded quota: <name>,
/// requested: ...`. A message that only holds the words "exceeded quota"
/// (a policy's or a webhook's own text) is not this shape.
const RESOURCE_QUOTA_DENIAL: &str = "is forbidden: exceeded quota: ";

/// Whether a `pods.create` answered with `code` and `message` may be the
/// step's `k8s_overlay`'s fault, so the launch asks the API server again
/// with dry runs. A 400 or 422 is an object the API server will not accept.
/// A 403 is an admission denial (Pod Security, a LimitRange, an admission
/// policy or webhook) or an RBAC denial; the dry runs tell them apart,
/// because an RBAC denial fails the dry run without the overlay too
/// (git-bug 54b98bf). A ResourceQuota denial is not: the plugin evaluates
/// dry runs too, so the same Pod is denied again and the Pod without the
/// overlay (asking for less) passes, yet the same Pod is admitted once
/// other Pods finish. It stays a launch error the scheduler retries.
pub(crate) fn overlay_may_be_refused(code: u16, message: &str) -> bool {
    match code {
        400 | 422 => true,
        403 => !message.contains(RESOURCE_QUOTA_DENIAL),
        _ => false,
    }
}

/// What a dry-run create of a Pod answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DryRun {
    /// The API server would admit the Pod.
    Passes,
    /// The API server refused it with a `Status` of `code` and `message`.
    Denied { code: u16, message: String },
    /// Anything else: a transport error, an answer that is not a `Status`.
    Failed,
}

/// A dry-run create (`?dryRun=All`) of `pod`: the API server runs
/// validation and admission (webhooks, policies, quota) and stores nothing.
pub(crate) async fn dry_run_create(pods: &Api<Pod>, pod: &Pod) -> DryRun {
    match dry_run_stored(pods, pod).await {
        Ok(_) => DryRun::Passes,
        Err(kube::Error::Api(ae)) => DryRun::Denied {
            code: ae.code,
            message: ae.message,
        },
        Err(e) => {
            tracing::info!(error = %e, "a dry-run create of a step Pod failed");
            DryRun::Failed
        }
    }
}

/// The Pod the API server would store for `pod`, from a dry-run create
/// (`?dryRun=All`): validation, admission and the API server's own changes
/// (a field of a feature gate that is off dropped) run, and nothing is
/// stored.
pub(crate) async fn dry_run_stored(pods: &Api<Pod>, pod: &Pod) -> Result<Pod, kube::Error> {
    let dry_run = PostParams {
        dry_run: true,
        ..Default::default()
    };
    pods.create(&dry_run, pod).await
}

/// The most bytes of an API server message a step failure carries. The
/// message reaches the Run's author; a webhook's text can be long.
const ADMISSION_MESSAGE_MAX_BYTES: usize = 1024;

/// What a cut message ends with, so a reader sees it was cut.
const ADMISSION_MESSAGE_CUT: &str = "…";

/// `message` cut to [`ADMISSION_MESSAGE_MAX_BYTES`] on a char boundary,
/// with [`ADMISSION_MESSAGE_CUT`] after a cut. A cut can fall inside a
/// secret value the message quotes; the server redacts a failure cause up
/// to its end, so the value's first bytes there are `***` too.
pub(crate) fn capped_admission_message(message: &str) -> std::borrow::Cow<'_, str> {
    if message.len() <= ADMISSION_MESSAGE_MAX_BYTES {
        return message.into();
    }
    let mut end = ADMISSION_MESSAGE_MAX_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ADMISSION_MESSAGE_CUT}", &message[..end]).into()
}

/// The name every step Pod admission policy the chart renders starts with
/// (deploy/helm/scarab/templates/admission-policy.yaml), as the API server
/// quotes it in a denial: `ValidatingAdmissionPolicy '<name>' with binding
/// '<name>' denied request: <message>`.
const STEP_POD_POLICY_DENIAL: &str = "ValidatingAdmissionPolicy 'scarab-step-pods.";

/// The step's failure when `pods.create` was denied by the chart's step Pod
/// admission policy (git-bug 07f0de3), or `None` for any other error. The
/// policy refuses a Pod that names another Secret or ServiceAccount, or a
/// host namespace or path; that does not pass on a retry, so the step fails
/// with the API server's reason instead of a launch error the scheduler
/// retries until the Run dead-letters. A denial is a 403 (the policy's
/// `reason: Forbidden`) or a 422 (a validation with no reason, or one that
/// could not be evaluated under `failurePolicy: Fail`).
pub(crate) fn admission_policy_refusal(e: &kube::Error) -> Option<ExecError> {
    match e {
        kube::Error::Api(ae)
            if matches!(ae.code, 403 | 422) && ae.message.contains(STEP_POD_POLICY_DENIAL) =>
        {
            Some(ExecError::Refused(format!(
                "the cluster's step Pod admission policy refused the step Pod: {}",
                capped_admission_message(&ae.message)
            )))
        }
        _ => None,
    }
}

/// The step's failure when `pods.create` answered `code` with `message`
/// for a step with a `k8s_overlay`, or `None` to keep the launch error.
/// `with_overlay` is what a dry-run create of the same Pod answered after
/// that, and `passes_without_overlay` whether the Pod without the overlay
/// passed a dry-run create (`None`: not asked). The fault is the overlay's
/// only when the same Pod is denied again in a way that may be the
/// overlay's (a denial gone by the dry run was of the moment) and the Pod
/// without the overlay passes. The failure carries the dry run's message.
pub(crate) fn overlay_refusal(
    code: u16,
    message: &str,
    with_overlay: Option<&DryRun>,
    passes_without_overlay: Option<bool>,
) -> Option<ExecError> {
    if !overlay_may_be_refused(code, message) || passes_without_overlay != Some(true) {
        return None;
    }
    match with_overlay {
        Some(DryRun::Denied { code, message }) if overlay_may_be_refused(*code, message) => {
            Some(ExecError::Refused(format!(
                "the step's k8s_overlay makes a Pod Kubernetes refuses: {}",
                capped_admission_message(message)
            )))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{admission_policy_refusal, capped_admission_message, overlay_refusal, DryRun};
    use crate::executor::debug::DebugLauncher;
    use crate::executor::K8sExecutor;
    use crate::test_support::{busybox, step_with_attempt};
    use scarab_engine::{ExecError, Executor};

    // The API server's text for a Pod Security denial (the pod-security
    // admission plugin's `violates PodSecurity %q: %s`, prefixed with the
    // Forbidden status's `pods "<name>" is forbidden: `).
    const POD_SECURITY_DENIAL: &str = "pods \"x\" is forbidden: violates PodSecurity \
        \"restricted:latest\": allowPrivilegeEscalation != false (container \"step\" must set \
        securityContext.allowPrivilegeEscalation=false)";

    // The LimitRanger admission plugin's text for a limit above the range's max.
    const LIMIT_RANGE_DENIAL: &str =
        "pods \"x\" is forbidden: maximum cpu usage per Container is 1, but limit is 2";

    // The ResourceQuota admission plugin's text.
    const QUOTA_DENIAL: &str = "pods \"x\" is forbidden: exceeded quota: steps, requested: pods=1";

    // RT-R2-1, git-bug 54b98bf: an overlay that keeps to the author's fields
    // can make a Pod the API server refuses. A 400 or 422, or a 403 from Pod
    // Security or a LimitRange, for a Pod that passes a dry run without the
    // overlay fails the step with the API's reason. A dry run that fails too
    // (an invalid operator baseline, an RBAC denial), a step with no overlay
    // (not asked), a quota denial (a retry passes once other Pods finish) and
    // a 500 stay launch errors.
    #[test]
    fn a_pod_kubernetes_refuses_fails_the_step_only_when_the_overlay_is_the_cause() {
        let invalid =
            "Pod \"x\" is invalid: spec.nodeSelector: Invalid value: \"not a label value!\"";
        for (code, message) in [
            (400, invalid),
            (422, invalid),
            (403, POD_SECURITY_DENIAL),
            (403, LIMIT_RANGE_DENIAL),
        ] {
            let again = denied(code, message);
            match overlay_refusal(code, message, Some(&again), Some(true)) {
                Some(ExecError::Refused(m)) => {
                    assert!(m.contains("k8s_overlay") && m.contains(message), "{m}")
                }
                other => panic!("{code} {message}: {other:?}"),
            }
            assert!(overlay_refusal(code, message, Some(&again), Some(false)).is_none());
            assert!(overlay_refusal(code, message, Some(&again), None).is_none());
            assert!(overlay_refusal(code, message, None, Some(true)).is_none());
        }
        let quota = denied(403, QUOTA_DENIAL);
        assert!(overlay_refusal(403, QUOTA_DENIAL, Some(&quota), Some(true)).is_none());
        assert!(overlay_refusal(500, "etcd", Some(&denied(500, "etcd")), Some(true)).is_none());
    }

    fn denied(code: u16, message: &str) -> DryRun {
        DryRun::Denied {
            code,
            message: message.into(),
        }
    }

    // M1 / RT-14: a 403 for a step with a `k8s_overlay` is the overlay's
    // fault only when the same Pod is denied again by a dry run and the
    // Pod without the overlay passes. A denial gone by the dry run (a
    // ServiceAccount created a moment later, a webhook that answers per
    // call) stays a launch error; a policy's text that holds the words
    // "exceeded quota" is not the ResourceQuota plugin's shape and fails the
    // step; the plugin's own shape is denied twice (it evaluates dry runs)
    // and stays a launch error; RBAC fails both dry runs.
    #[test]
    fn a_403_is_the_overlays_only_when_a_dry_run_denies_it_again() {
        let budget = "admission webhook \"budget.example.com\" denied the request: team GPU \
            budget in use, retry when a Pod finishes";
        let no_sa = "pods \"x\" is forbidden: error looking up service account \
            ci-steps/deployer: serviceaccount \"deployer\" not found";
        for transient in [budget, no_sa] {
            assert!(
                overlay_refusal(403, transient, Some(&DryRun::Passes), Some(true)).is_none(),
                "{transient}"
            );
            assert!(overlay_refusal(403, transient, Some(&DryRun::Failed), Some(true)).is_none());
        }
        let kyverno = "admission webhook \"validate.kyverno.svc-fail\" denied the request: \
            policy Pod/ci-steps/x: gpu-limit: this team exceeded quota of 1 GPU per Pod";
        let vap = "pods \"x\" is forbidden: ValidatingAdmissionPolicy 'max-gpu' with binding \
            'b' denied request: step exceeded quota for nvidia.com/gpu (max 1)";
        for policy in [kyverno, vap] {
            match overlay_refusal(403, policy, Some(&denied(403, policy)), Some(true)) {
                Some(ExecError::Refused(m)) => assert!(m.contains(policy), "{m}"),
                other => panic!("{policy}: {other:?}"),
            }
        }
        // Denied again, but by the quota this time: a launch error.
        assert!(
            overlay_refusal(403, kyverno, Some(&denied(403, QUOTA_DENIAL)), Some(true)).is_none()
        );
        let rbac = "pods is forbidden: User \"system:serviceaccount:scarab:scarab\" cannot \
            create resource \"pods\" in API group \"\" in the namespace \"ci-steps\"";
        assert!(overlay_refusal(403, rbac, Some(&denied(403, rbac)), Some(false)).is_none());
    }

    /// A `Status` body from `tests/fixtures/denials` (see its README).
    fn recorded_denial(file: &str) -> kube::core::Status {
        let path = format!(
            "{}/tests/fixtures/denials/{file}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let body = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    /// Classify the recorded denial `case` with the Pod without the overlay
    /// passing. `the_overlays`: the step fails with the dry run's message;
    /// otherwise it stays a launch error the scheduler retries. None is the
    /// chart's step Pod policy. Returns the code the create was answered with.
    fn check_recorded(case: &str, the_overlays: bool) -> u16 {
        let create = recorded_denial(case);
        let dry_run = recorded_denial(&format!("{case}.dry_run"));
        assert_eq!(create.code, dry_run.code, "{case}");
        let got = overlay_refusal(
            create.code,
            &create.message,
            Some(&denied(dry_run.code, &dry_run.message)),
            Some(true),
        );
        match (the_overlays, got) {
            (true, Some(ExecError::Refused(m))) => {
                assert!(m.contains(&dry_run.message), "{case}: {m}")
            }
            (false, None) => {}
            (_, got) => panic!("{case}: {got:?}"),
        }
        let code = create.code;
        let e = kube::Error::Api(create.boxed());
        assert!(admission_policy_refusal(&e).is_none(), "{case}");
        code
    }

    // git-bug 1d983fd: the denials Kubernetes' built-in admission answers a
    // Pod create and a dry-run create with, as `just test record-denials`
    // records them: a ValidatingAdmissionPolicy (403 or 422), a LimitRange
    // and Pod Security are the overlay's; a ResourceQuota is not.
    #[test]
    fn recorded_builtin_denials_are_classified() {
        for (case, code, the_overlays) in [
            ("vap_forbidden", 403, true),
            ("vap_invalid", 422, true),
            ("limit_range", 403, true),
            ("pod_security", 403, true),
            ("resource_quota", 403, false),
        ] {
            assert_eq!(check_recorded(case, the_overlays), code, "{case}");
        }
    }

    // git-bug 1d983fd: the same for Kyverno, Gatekeeper and a ResourceQuota
    // with a scope, as `just test record-webhook-denials` records them. The
    // two webhooks' messages have the words "exceeded quota" and are the
    // overlay's: a retry never passes. A quota with a scope is not, like one
    // without; a Pod with no limit for a resource that quota counts is
    // refused each time, so that one is the overlay's.
    #[test]
    fn recorded_webhook_and_scoped_quota_denials_are_classified() {
        for case in ["kyverno", "gatekeeper"] {
            let message = recorded_denial(case).message;
            assert!(message.contains("exceeded quota"), "{case}: {message}");
            check_recorded(case, true);
        }
        check_recorded("quota_scoped", false);
        check_recorded("quota_scoped_unset", true);
    }

    // m8: the API server's message reaches the Run's author; both failures
    // copy at most 1,024 bytes of it, cut on a char boundary and marked
    // with `…` where it was cut.
    #[test]
    fn the_copied_admission_message_is_capped_at_1024_bytes() {
        // 1,023 ASCII bytes, then a 3-byte char across the 1,024th byte.
        let long = format!("{}€{}", "a".repeat(1023), "b".repeat(4000));
        let copied = |m: String, prefix: &str| m.strip_prefix(prefix).unwrap().to_string();
        let Some(ExecError::Refused(m)) =
            overlay_refusal(422, &long, Some(&denied(422, &long)), Some(true))
        else {
            panic!("refused");
        };
        let m = copied(m, "the step's k8s_overlay makes a Pod Kubernetes refuses: ");
        assert_eq!(m, format!("{}…", "a".repeat(1023)));
        let policy = format!(
            "pods \"x\" is forbidden: ValidatingAdmissionPolicy 'scarab-step-pods.ci' {}",
            "é".repeat(2000)
        );
        let e = kube::Error::Api(
            kube::core::Status::failure(&policy, "Forbidden")
                .with_code(403)
                .boxed(),
        );
        let Some(ExecError::Refused(m)) = admission_policy_refusal(&e) else {
            panic!("refused");
        };
        let m = copied(
            m,
            "the cluster's step Pod admission policy refused the step Pod: ",
        );
        let kept = m.strip_suffix('…').expect("the cut is marked");
        assert!(kept.len() <= 1024 && kept.len() > 1020, "{}", kept.len());
        assert!(policy.starts_with(kept));
        // A short message is copied whole.
        assert_eq!(capped_admission_message("short"), "short");
    }

    /// `launch` against a fake API server that has no Pod and answers the
    /// Pod create with `code` and `message`, as Kubernetes does: a `Status`.
    /// Returns the errors of a step launch, a shared-service launch and a
    /// debug Pod launch, in that order.
    async fn launch_refused_with(
        code: u16,
        reason: &'static str,
        message: &'static str,
    ) -> [ExecError; 3] {
        use axum::http::{Method, StatusCode};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let status = |code: u16, reason: &str, message: &str| {
            (
                StatusCode::from_u16(code).unwrap(),
                axum::Json(serde_json::json!({
                    "kind": "Status", "apiVersion": "v1", "metadata": {},
                    "status": "Failure", "message": message, "reason": reason, "code": code,
                })),
            )
        };
        let app = axum::Router::new().fallback(move |method: Method| async move {
            if method == Method::POST {
                status(code, reason, message)
            } else {
                status(404, "NotFound", "pods \"scarab-x\" not found")
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = kube::Config::new(format!("http://{addr}").parse().unwrap());
        let client = kube::Client::try_from(config).unwrap();
        let exec = K8sExecutor::with_client("ci-steps", client);
        let step = step_with_attempt("run-1", "build", "a1");
        let service = scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            ..Default::default()
        };
        [
            exec.launch(&step, &busybox()).await.expect_err("step"),
            exec.launch_service(&step.run, 0, "db", &service, None)
                .await
                .expect_err("service"),
            exec.launch_debug(&step, "busybox:latest", &Default::default(), None, 60, None)
                .await
                .err()
                .expect("debug"),
        ]
    }

    /// A debug shell's Pod carries the label that opens the node metadata
    /// service when the operator named the Run's org, and not for another
    /// org's Run (git-bug dc03e80). The fake API server keeps the Pod's
    /// labels and refuses the create, so nothing waits for a Pod.
    #[tokio::test]
    async fn a_debug_shell_is_labelled_for_a_named_org_only() {
        use std::sync::{Arc, Mutex};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let labels = Arc::new(Mutex::new(Vec::new()));
        let seen = labels.clone();
        let app = axum::Router::new().fallback(move |body: axum::body::Bytes| {
            let seen = seen.clone();
            async move {
                let pod: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let label = pod["metadata"]["labels"]["scarab.io/node-metadata"].clone();
                seen.lock().unwrap().push(label);
                axum::http::StatusCode::FORBIDDEN
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = kube::Config::new(format!("http://{addr}").parse().unwrap());
        let exec = K8sExecutor::with_client("ci", kube::Client::try_from(config).unwrap())
            .with_placement(crate::PlacementConfig {
                node_metadata_orgs: vec!["acme".into()],
                ..Default::default()
            });
        let step = step_with_attempt("run-1", "build", "a1");
        for org in [Some("acme"), Some("other"), None] {
            exec.launch_debug(&step, "busybox:1.36", &Default::default(), None, 60, org)
                .await
                .err()
                .expect("the create is refused");
        }
        assert_eq!(
            *labels.lock().unwrap(),
            [
                serde_json::json!("allowed"),
                Default::default(),
                Default::default()
            ]
        );
    }

    /// The fake API server's answers to the Pod creates of an overlaid
    /// step: `None` admits the Pod (a 201 with the Pod back), `Some` is a
    /// `Status` with that code and message.
    #[derive(Clone, Copy)]
    struct OverlaidAnswers {
        /// The real create.
        real: (u16, &'static str),
        /// A dry-run create of the Pod with the overlay.
        with_overlay: Option<(u16, &'static str)>,
        /// A dry-run create of the Pod without the overlay.
        without_overlay: Option<(u16, &'static str)>,
    }

    /// `launch` of a step with a `k8s_overlay` (`nodeSelector: {gpu:
    /// a100}`) against a fake API server that has no Pod and answers each
    /// Pod create as `answers` says, telling a dry run (`?dryRun=All`) from
    /// the real create and the overlaid Pod from the one without the
    /// overlay by its body. Returns the error and every create it got:
    /// `(dry run, overlaid)`.
    async fn launch_overlaid_refused_with(
        answers: OverlaidAnswers,
    ) -> (ExecError, Vec<(bool, bool)>) {
        use axum::http::{Method, StatusCode, Uri};
        use axum::response::IntoResponse;
        use std::sync::{Arc, Mutex};
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        // As the API server answers: the `reason` goes with the code (kube's
        // `get_opt` reads a missing Pod from `reason: NotFound`).
        let status = |code: u16, message: &str| {
            let reason = match code {
                400 => "BadRequest",
                403 => "Forbidden",
                404 => "NotFound",
                422 => "Invalid",
                _ => "InternalError",
            };
            (
                StatusCode::from_u16(code).unwrap(),
                axum::Json(serde_json::json!({
                    "kind": "Status", "apiVersion": "v1", "metadata": {},
                    "status": "Failure", "message": message, "reason": reason,
                    "code": code,
                })),
            )
                .into_response()
        };
        let creates = Arc::new(Mutex::new(Vec::new()));
        let seen = creates.clone();
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    if method != Method::POST {
                        return status(404, "pods \"scarab-x\" not found");
                    }
                    let is_dry_run = uri.query().is_some_and(|q| q.contains("dryRun=All"));
                    let pod: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let overlaid = pod["spec"]["nodeSelector"]["gpu"] == "a100";
                    seen.lock().unwrap().push((is_dry_run, overlaid));
                    let answer = match (is_dry_run, overlaid) {
                        (false, _) => Some(answers.real),
                        (true, true) => answers.with_overlay,
                        (true, false) => answers.without_overlay,
                    };
                    match answer {
                        Some((code, message)) => status(code, message),
                        None => (
                            StatusCode::CREATED,
                            [("content-type", "application/json")],
                            body,
                        )
                            .into_response(),
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = kube::Config::new(format!("http://{addr}").parse().unwrap());
        let client = kube::Client::try_from(config).unwrap();
        let exec = K8sExecutor::with_client("ci-steps", client);
        let step = step_with_attempt("run-1", "build", "a1");
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec": {"nodeSelector": {"gpu": "a100"}}}));
        let err = exec.launch(&step, &spec).await.expect_err("launch");
        let creates = creates.lock().unwrap().clone();
        (err, creates)
    }

    // git-bug 54b98bf: a 403 from Pod Security for a step Pod whose
    // overlay is the cause failed with a launch error the scheduler retried
    // until the Run dead-lettered. When the same Pod is denied again by a
    // dry run and passes one without its overlay, the step fails with the
    // API's reason. An RBAC denial fails the dry run without the overlay
    // too, and a ResourceQuota denial is not asked about; both stay launch
    // errors.
    #[tokio::test]
    async fn a_403_for_a_pod_that_passes_a_dry_run_without_its_overlay_fails_the_step() {
        let (err, creates) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, POD_SECURITY_DENIAL),
            with_overlay: Some((403, POD_SECURITY_DENIAL)),
            without_overlay: None,
        })
        .await;
        match err {
            ExecError::Refused(m) => assert!(m.contains(POD_SECURITY_DENIAL), "{m}"),
            other => panic!("Pod Security: {other:?}"),
        }
        assert_eq!(creates, [(false, true), (true, true), (true, false)]);
        let rbac = "pods is forbidden: User \"system:serviceaccount:scarab:scarab\" cannot \
            create resource \"pods\" in API group \"\" in the namespace \"ci-steps\"";
        let (err, _) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, rbac),
            with_overlay: Some((403, rbac)),
            without_overlay: Some((403, rbac)),
        })
        .await;
        assert!(matches!(err, ExecError::Launch(_)), "RBAC: {err:?}");
    }

    // M1 / RT-14: the real create is denied by a webhook or a missing
    // ServiceAccount, and the dry run of the same Pod a moment later
    // passes: the denial was of the moment, so it stays a launch error the
    // scheduler retries (0.7.0's behaviour), and the Pod without the
    // overlay is not asked about.
    #[tokio::test]
    async fn a_403_gone_by_the_dry_run_stays_a_launch_error() {
        for transient in [
            "admission webhook \"budget.example.com\" denied the request: team GPU budget in \
             use, retry when a Pod finishes",
            "pods \"scarab-build-a1-0\" is forbidden: error looking up service account \
             ci-steps/deployer: serviceaccount \"deployer\" not found",
        ] {
            let (err, creates) = launch_overlaid_refused_with(OverlaidAnswers {
                real: (403, transient),
                with_overlay: None,
                without_overlay: None,
            })
            .await;
            assert!(matches!(err, ExecError::Launch(_)), "{transient}: {err:?}");
            assert_eq!(creates, [(false, true), (true, true)], "{transient}");
        }
    }

    // M1 / RT-14: a policy that denies the overlaid Pod on every request
    // fails the step even when its text holds the words "exceeded quota";
    // only the ResourceQuota plugin's shape (`is forbidden: exceeded quota:
    // <name>`), which it gives the dry run too, stays a launch error.
    #[tokio::test]
    async fn only_the_resource_quota_shape_of_exceeded_quota_is_retried() {
        let policy = "admission webhook \"validate.kyverno.svc-fail\" denied the request: \
            policy Pod/ci-steps/x: gpu-limit: this team exceeded quota of 1 GPU per Pod";
        let (err, _) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, policy),
            with_overlay: Some((403, policy)),
            without_overlay: None,
        })
        .await;
        match err {
            ExecError::Refused(m) => assert!(m.contains("gpu-limit"), "{m}"),
            other => panic!("policy: {other:?}"),
        }
        let (err, creates) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, QUOTA_DENIAL),
            with_overlay: Some((403, QUOTA_DENIAL)),
            without_overlay: None,
        })
        .await;
        assert!(matches!(err, ExecError::Launch(_)), "quota: {err:?}");
        assert_eq!(creates, [(false, true)], "a quota denial asks nothing more");
        // A transient denial whose dry run meets the quota: a launch error.
        let (err, _) = launch_overlaid_refused_with(OverlaidAnswers {
            real: (403, policy),
            with_overlay: Some((403, QUOTA_DENIAL)),
            without_overlay: None,
        })
        .await;
        assert!(
            matches!(err, ExecError::Launch(_)),
            "quota on the dry run: {err:?}"
        );
    }

    // git-bug 07f0de3: the chart's step Pod admission policy denies the
    // Pod create (a step Pod naming another Secret, say). The refusal does
    // not pass on a retry, so the step fails with the API's reason
    // (`Refused`) instead of a launch error the scheduler retries until the
    // Run dead-letters; a shared-service Pod and a debug Pod get the same
    // `Refused`. A 403 from anything else (a quota, RBAC, another policy)
    // stays what it was: a launch error (`Other` for the debug Pod).
    #[tokio::test]
    async fn a_pod_the_step_pod_admission_policy_denies_fails_the_step() {
        let denial = "pods \"scarab-build-a1-0\" is forbidden: ValidatingAdmissionPolicy \
            'scarab-step-pods.ci.scarab' with binding 'scarab-step-pods.ci.scarab' denied \
            request: Scarab step Pod policy: a Secret volume names a Secret that is not the \
            Pod's own";
        for code in [403, 422] {
            for (what, err) in ["step", "service", "debug"]
                .into_iter()
                .zip(launch_refused_with(code, "Forbidden", denial).await)
            {
                match err {
                    ExecError::Refused(m) => {
                        assert!(
                            m.contains("Scarab step Pod policy: a Secret volume"),
                            "{what}: {m}"
                        )
                    }
                    other => panic!("{what} {code}: {other:?}"),
                }
            }
        }
        for (code, message) in [
            (
                403,
                "pods \"x\" is forbidden: exceeded quota: steps, requested: pods=1",
            ),
            (
                403,
                "pods \"x\" is forbidden: ValidatingAdmissionPolicy 'other' with binding \
                 'other' denied request: no",
            ),
            (
                500,
                "ValidatingAdmissionPolicy 'scarab-step-pods.ci.scarab' etcd timeout",
            ),
        ] {
            let [step, service, debug] = launch_refused_with(code, "Forbidden", message).await;
            assert!(
                matches!(step, ExecError::Launch(_)),
                "{code} {message}: {step:?}"
            );
            assert!(
                matches!(service, ExecError::Launch(_)),
                "{code} {message}: {service:?}"
            );
            assert!(
                matches!(debug, ExecError::Other(_)),
                "{code} {message}: {debug:?}"
            );
        }
    }
}
