use crate::event::{TriggerKind, WebhookDelivery};
use crate::port::ForgePort;
use crate::refs::{RefKind, RepoRef};
use crate::status::{Status, StatusState};

/// What an implementation under test must provide: a repo the port can
/// read, with known content at a known ref, and a raw delivery that
/// normalizes to a push on that repo.
pub struct ContractFixture {
    /// The repo the port serves.
    pub repo: RepoRef,
    /// A ref that resolves on that repo.
    pub r#ref: String,
    /// The commit sha `r#ref` resolves to.
    pub commit_sha: String,
    /// A directory listable at `r#ref`…
    pub dir: String,
    /// …containing this `(path, content)` file, readable at `r#ref`.
    pub known_file: (String, Vec<u8>),
    /// A raw webhook delivery that normalizes to a `push` on `repo`.
    pub push_delivery: WebhookDelivery,
    /// A branch name `list_refs` must surface, if the fixture can name one.
    /// When set, the suite also asserts a substring `query` narrows to it;
    /// `None` skips the ref assertions (only that `list_refs` doesn't error).
    pub known_branch: Option<String>,
}

/// Assert the full port contract. Panics on violation — designed to be the
/// body of a `#[tokio::test]` per adapter.
pub async fn assert_contract(port: &dyn ForgePort, fx: &ContractFixture) {
    // Capability: resolve a ref to a commit.
    let commit = port
        .latest_commit(&fx.repo, &fx.r#ref)
        .await
        .expect("latest_commit resolves the ref");
    assert_eq!(
        commit.sha, fx.commit_sha,
        "ref resolves to the expected commit"
    );

    // Capability: read a file at a ref.
    let bytes = port
        .read_file_at_ref(&fx.repo, &fx.r#ref, &fx.known_file.0)
        .await
        .expect("read_file_at_ref serves a known file");
    assert_eq!(bytes, fx.known_file.1, "file content matches");

    // Capability: list a directory at a ref (contains the known file).
    let paths = port
        .list_dir_at_ref(&fx.repo, &fx.r#ref, &fx.dir)
        .await
        .expect("list_dir_at_ref lists the dir");
    assert!(
        paths.contains(&fx.known_file.0),
        "dir listing contains {} (got {paths:?})",
        fx.known_file.0
    );

    // Capability: ingest + normalize an event into the canonical vocabulary.
    let event = port
        .normalize_event(fx.push_delivery.clone())
        .await
        .expect("normalize_event handles a push delivery");
    assert_eq!(
        event.trigger_kind(),
        TriggerKind::Push,
        "normalizes to push"
    );
    assert_eq!(event.repo(), Some(&fx.repo), "event carries the RepoRef");

    // Capability: post a status — the run deep-link is REQUIRED.
    port.set_status(
        &fx.repo,
        &commit,
        Status {
            context: "scarab".into(),
            state: StatusState::Pending,
            target_url: "https://scarab.example/runs/r1".into(),
            description: None,
        },
    )
    .await
    .expect("set_status accepts a status with a run deep-link");

    // Capability: register a webhook (real on Forgejo; a no-op adapter
    // must still ACCEPT it).
    port.register_webhook(
        &fx.repo,
        &crate::HookRegistration {
            callback_url: "https://scarab.example/webhooks/x".into(),
            secret: Some("contract-secret".into()),
            replaces: Vec::new(),
        },
    )
    .await
    .expect("register_webhook accepted");

    // Capability: list the repo's branches/tags for the ref picker.
    let refs = port
        .list_refs(&fx.repo, None)
        .await
        .expect("list_refs enumerates branches and tags");
    if let Some(branch) = &fx.known_branch {
        assert!(
            refs.iter()
                .any(|r| r.kind == RefKind::Branch && &r.name == branch),
            "list_refs surfaces the known branch {branch} (got {refs:?})"
        );
        // A substring `query` narrows by name (case-insensitive).
        let needle = &branch[..branch.len().min(3)];
        let narrowed = port
            .list_refs(&fx.repo, Some(&needle.to_uppercase()))
            .await
            .expect("list_refs accepts a query");
        assert!(
            narrowed.iter().any(|r| &r.name == branch),
            "a substring query still matches the known branch"
        );
        assert!(
            narrowed
                .iter()
                .all(|r| r.name.to_lowercase().contains(&needle.to_lowercase())),
            "every returned ref matches the query substring"
        );
    }

    // Capability: mint a scoped checkout credential; read-only honored.
    let cred = port
        .mint_checkout_credential(&fx.repo, true)
        .await
        .expect("mint_checkout_credential");
    assert!(!cred.token.is_empty(), "credential carries a secret");
    assert!(!cred.username.is_empty(), "credential carries a username");
    assert!(
        cred.read_only,
        "read_only: true must be honored, never widened"
    );
    assert!(
        cred.expires_at > 0,
        "credential carries an expiry (short TTL)"
    );
}
