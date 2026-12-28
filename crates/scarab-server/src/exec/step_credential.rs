//! Step credentials (ADR-0090): asking the plugin that serves a
//! `certificate` cloud identity for a Step's credential.
//!
//! 1. At a Step's launch and at each refresh, [`StepCredentialExchanger`]
//!    starts an exchange (a [`StepCredentialExchange`] row, single use, about
//!    a minute) and asks the plugin for the Step's credential: `POST
//!    /step-credential` on its endpoint port, with the exchange token, the
//!    identity's id and name and its settings, and, when the plugin's
//!    manifest declares a host template, the host the broker will send the
//!    exchange's requests to, which the plugin's signature covers.
//! 2. The plugin makes a key and sends core a CSR on the broker
//!    ([`crate::api::plugin::step_credential`], `POST
//!    /_scarab/plugin/v1/step-credential/sign`): core checks
//!    the token, signs a leaf for the CSR's key (the subject is core's, never
//!    the CSR's), records it on the exchange and returns it with its issuer.
//! 3. The plugin sends the cloud its signed request through the broker's
//!    passthrough route, which forwards only what the manifest's exchange
//!    rules admit ([`crate::plugin::broker_proxy`]).
//! 4. The plugin answers step 1 with the credential document and its
//!    expiry, which core checks ([`StepCredentialExchanger::exchange`]) and
//!    ends the exchange. The document must be a JSON object, and every
//!    string in it of 16 bytes or more must be one a successful passthrough
//!    response of the exchange carried, so a plugin cannot return a credential it got for another
//!    identity. A plugin that has none answers another status and
//!    `{"error": …}`, its reason in words ([`PluginWords`]).
//!
//! # Why there is no credential
//!
//! The Run page is read by everyone who can view the Run, so it says only
//! what core saw itself ([`ExchangeFailure::seen`]): what the broker recorded
//! of the cloud's last answer (its status, and the error type from the
//! header the manifest names), or that there was none. A plugin may name one
//! of core's reasons beside its words ([`StepCredentialRefusalReason`]); the
//! page then has core's sentence for it, as what the plugin says, when the
//! broker saw the cloud refuse and give the exchange no success.
//!
//! The plugin's words are text from code an org admin installed. They go to
//! the server's log only, and are read as if the plugin lies:
//!
//! - It publishes the credential it just got: no words are kept once the
//!   cloud answered any request of the exchange with success, which the
//!   broker records, not the plugin.
//! - It publishes an earlier credential or its private key: nothing here
//!   stops that. Dropping text with a long opaque run ([`holds_opaque_run`])
//!   catches a plugin that quotes a key by accident; one that means to only
//!   has to break the key up or write it in other letters.
//! - It forges another line or hides text: the words are one bounded line
//!   inside quotation marks, with no quotation mark, backtick, control, bidi
//!   or zero-width character in it ([`PluginWords`]).
//!
//! No other text of the plugin's leaves this module: an answer core cannot
//! read or accept is described in core's words and numbers, never quoted
//! (a JSON error quotes the field or value it stopped at).
//!
//! The exchange is a Postgres row rather than a token core signs, because
//! the plugin's calls may land on any replica, the token signs once (a
//! conditional update decides which of two racing calls wins), and the
//! broker needs the certificate core issued to match the plugin's request
//! against.

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use base64::Engine;

use scarab_cloud_identity::signing::CredentialStep;
use scarab_cloud_identity::{
    exchange_token_sha256, CarriedStrings, CloudIdentity, CloudRefusal, ExchangeAnswers,
    StepCredentialExchange, StepCredentialExchangeStore, STEP_CREDENTIAL_EXCHANGE_TTL_MS,
};
use scarab_engine::Clock;
use scarab_engine::MIN_DOCUMENT_STRING_BYTES;
use scarab_plugin::{
    InstallationState, PluginConnectionAuthScheme, PluginInstallation, PluginStore,
    PluginStoreError, StepCredentialAnswer, StepCredentialIdentity, StepCredentialRefusal,
    StepCredentialRefusalReason, StepCredentialRequest, STEP_CREDENTIAL_PATH,
};

use crate::base::text::{holds_opaque_run, is_invisible};
use crate::plugin::broker_proxy::resolve_exchange_destination;
use crate::plugin::upstream::PluginUpstream;

/// The largest credential document core accepts, decoded.
pub const MAX_CREDENTIAL_DOCUMENT_BYTES: usize = 16 * 1024;

/// The furthest in the future a credential document may expire: a document
/// that lives longer than a day's Step is not one core refreshes. The
/// document stays in its unit's redaction set this long whatever expiry
/// the plugin reports ([`scarab_engine::MountedValue::redacted_until`]).
pub const MAX_CREDENTIAL_LIFETIME_SECS: i64 = scarab_engine::MAX_CREDENTIAL_DOCUMENT_LIFETIME_SECS;

/// How long a refresh waits for a plugin's answer to `/step-credential`.
/// A launch waits as long as the plugin client allows (a minute); a
/// refresh runs beside other Attempts' refreshes
/// ([`crate::identity_refresh`]) and is retried a minute later, so a plugin
/// that does not answer is given up on sooner. A plugin's exchange is a CSR
/// signed on the broker and one or two calls to its cloud.
pub const REFRESH_EXCHANGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The largest answer core reads from a plugin's `/step-credential`: the
/// document base64-encoded, and room for the JSON around it.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// An installation that serves `certificate` identities now.
#[derive(Clone)]
pub(crate) struct ServingPlugin {
    pub installation: PluginInstallation,
    /// What the connection its exchange uses is bound to: a fixed
    /// destination, or the manifest's host template.
    pub exchange_base_url: String,
}

/// Why an installation serves no `certificate` identity now, for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotServing {
    /// It is not installed, or an admin's or the plugin runtime's decision
    /// withholds it ([`Withheld`]): the Step gets no credential.
    Withheld(String),
    /// This server cannot read it. That is no decision about the plugin, and
    /// another server may read it: a launch or a refresh is tried again.
    Unreadable(String),
}

impl std::fmt::Display for NotServing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Withheld(why) | Self::Unreadable(why)) = self;
        f.write_str(why)
    }
}

/// The installation of `org` named `plugin` when it serves `certificate`
/// identities now (`Ok(Ok)`), or why not (`Ok(Err)`, naming the plugin):
/// installed, readable, and nothing [`withheld`] names. One this server
/// cannot read is still withheld once an org admin killed it. A store
/// failure is the outer `Err`. Run creation and every launch and refresh
/// ask it.
pub(crate) async fn serving(
    plugins: &dyn PluginStore,
    org: &str,
    plugin: &str,
) -> Result<Result<ServingPlugin, NotServing>, String> {
    let withheld = |why: Withheld| Ok(Err(NotServing::Withheld(why.message(plugin))));
    let installation = match plugins.installation(org, plugin).await {
        Ok(Some(installation)) => installation,
        Ok(None) => {
            return Ok(Err(NotServing::Withheld(format!(
                "plugin `{plugin}` is not installed in the org"
            ))))
        }
        Err(PluginStoreError::Unreadable(u)) if u.state == Some(InstallationState::Killed) => {
            return withheld(Withheld::Killed)
        }
        Err(e) => return not_serving(e),
    };
    match exchange_binding(plugins, &installation).await {
        Ok(Ok(exchange_base_url)) => Ok(Ok(ServingPlugin {
            installation,
            exchange_base_url,
        })),
        Ok(Err(why)) => withheld(why),
        Err(e) => not_serving(e),
    }
}

/// `e` as a reason of the one installation it is about, or a store failure.
fn not_serving(e: PluginStoreError) -> Result<Result<ServingPlugin, NotServing>, String> {
    match e.unreadable() {
        Some(why) => Ok(Err(NotServing::Unreadable(why))),
        None => Err(format!("plugin store: {e}")),
    }
}

/// Why an installed plugin serves no `certificate` identity now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Withheld {
    /// An org admin killed it.
    Killed,
    /// The plugin runtime holds it.
    Held,
    /// It was not approved with `provide_step_credentials`, or its manifest
    /// has no `step_credential` registration.
    NotApproved,
    /// The connection slot its exchange uses is bound with a credential, so
    /// the broker would sign the plugin's requests to the cloud.
    ConnectionHasCredential { slot: String },
    /// The connection slot its exchange uses is not bound, so the broker has
    /// nowhere to forward the plugin's requests to the cloud.
    ConnectionUnbound { slot: String },
    /// The connection slot its exchange uses is bound to a host template the
    /// manifest no longer declares, since an upgrade, so the broker refuses
    /// the plugin's requests to the cloud.
    ConnectionHostChanged { slot: String },
}

impl Withheld {
    /// What a person is told, naming the installation `plugin`.
    pub(crate) fn message(&self, plugin: &str) -> String {
        match self {
            Self::Killed => format!("plugin `{plugin}` is killed"),
            Self::Held => format!("plugin `{plugin}` is held by the plugin runtime"),
            Self::NotApproved => {
                format!("plugin `{plugin}` was not approved to provide step credentials")
            }
            Self::ConnectionHasCredential { slot } => format!(
                "plugin `{plugin}`'s connection `{slot}` is bound with a credential; an org \
                 admin must bind it as passthrough"
            ),
            Self::ConnectionUnbound { slot } => format!(
                "plugin `{plugin}`'s connection `{slot}` is not bound: an org admin has not set \
                 where its exchange requests go"
            ),
            Self::ConnectionHostChanged { slot } => format!(
                "the host plugin `{plugin}` declares for its connection `{slot}` changed since \
                 it was bound; an org admin must bind the connection again"
            ),
        }
    }
}

/// Why `installation` serves no `certificate` identity now, `None` when it
/// serves them ([`exchange_binding`]).
pub(crate) async fn withheld(
    plugins: &dyn PluginStore,
    installation: &PluginInstallation,
) -> Result<Option<Withheld>, PluginStoreError> {
    Ok(exchange_binding(plugins, installation).await?.err())
}

/// What the connection `installation`'s exchange uses is bound to, when it
/// serves `certificate` identities now, or why it does not. It serves them
/// when it is enabled (not killed), not held by the plugin runtime,
/// approved with `provide_step_credentials` and a `step_credential`
/// registration, and with the connection its exchange uses bound as
/// passthrough, to a fixed host or to the host template its manifest
/// declares now, so the broker forwards the plugin's requests to the cloud.
/// The one rule Run creation, launches, refreshes and the plugins an
/// identity can name all read.
async fn exchange_binding(
    plugins: &dyn PluginStore,
    installation: &PluginInstallation,
) -> Result<Result<String, Withheld>, PluginStoreError> {
    if installation.state == InstallationState::Killed {
        return Ok(Err(Withheld::Killed));
    }
    if installation.held_by_the_runtime() {
        return Ok(Err(Withheld::Held));
    }
    let Some(registration) = installation
        .manifest
        .step_credential()
        .filter(|_| installation.manifest.provides_step_credentials())
    else {
        return Ok(Err(Withheld::NotApproved));
    };
    let slot = &registration.exchange.connection;
    // A passthrough slot holds `default` only (ADR 0097 §8).
    let bound = plugins
        .connection(&installation.id, slot, scarab_plugin::DEFAULT_CONNECTION)
        .await?;
    Ok(match bound {
        Some(c) if c.auth_scheme != PluginConnectionAuthScheme::None => {
            Err(Withheld::ConnectionHasCredential { slot: slot.clone() })
        }
        Some(c) if !registration.exchange.admits_base_url(&c.base_url) => {
            Err(Withheld::ConnectionHostChanged { slot: slot.clone() })
        }
        Some(c) => Ok(c.base_url),
        None => Err(Withheld::ConnectionUnbound { slot: slot.clone() }),
    })
}

/// A credential document a plugin returned for one Step.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ExchangedCredential {
    pub document: Vec<u8>,
    /// Unix seconds.
    pub expires_at: i64,
}

/// Why an exchange gave no credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExchangeFailure {
    /// Core's own account, for the server's log. It may name the plugin's
    /// address inside the cluster, and never quotes what the plugin
    /// answered.
    pub detail: String,
    /// The plugin's own reason, for the server's log.
    said: Option<PluginWords>,
    /// Which of core's reasons the plugin named.
    reason: Option<StepCredentialRefusalReason>,
    seen: Seen,
}

/// How far an exchange that gave no credential came, as core saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// The identity's settings name no host the manifest admits.
    NoDestination,
    /// Core could not start the exchange, or read what became of it.
    NotRun,
    /// The plugin could not be reached, or gave no whole answer.
    PluginSilent,
    /// The plugin took longer than core waits for it.
    PluginLate,
    /// The plugin answered without a credential core accepts, and the broker
    /// recorded no answer from the cloud: it refused the plugin's requests,
    /// could not reach the cloud, or got none.
    NoCloudAnswer,
    /// The cloud's last answer was a refusal.
    CloudRefused(CloudRefusal),
    /// The cloud's last answer was a success.
    CloudAnswered,
}

impl ExchangeFailure {
    fn new(seen: Seen, detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            said: None,
            reason: None,
            seen,
        }
    }

    /// What everyone who can view the Run is told, naming the installation
    /// `plugin`: core's words, the cloud's status and its error type, and
    /// core's sentence for the reason the plugin named.
    pub(crate) fn seen(&self, plugin: &str) -> String {
        let answered = self.answered(plugin);
        match self.reason {
            Some(reason) => format!(
                "{answered}. Plugin `{plugin}` says that {}",
                reason_words(reason)
            ),
            None => answered,
        }
    }

    fn answered(&self, plugin: &str) -> String {
        match &self.seen {
            Seen::NoDestination => "the identity's settings give the exchange no destination the \
                                    plugin's manifest admits"
                .to_string(),
            Seen::NotRun => format!("Scarab could not run the exchange with plugin `{plugin}`"),
            Seen::PluginSilent => format!("plugin `{plugin}` did not answer"),
            Seen::PluginLate => format!("plugin `{plugin}` did not answer in time"),
            Seen::NoCloudAnswer => format!(
                "plugin `{plugin}` gave no usable credential, and Scarab saw no answer from the \
                 cloud"
            ),
            Seen::CloudRefused(CloudRefusal {
                status,
                error_type: Some(error_type),
            }) => format!("the cloud answered {status} ({error_type})"),
            Seen::CloudRefused(CloudRefusal { status, .. }) => {
                format!("the cloud answered {status}")
            }
            Seen::CloudAnswered => format!(
                "the cloud answered with success, and plugin `{plugin}` gave no usable credential"
            ),
        }
    }

    /// Whether the answer was no, and stays no until someone changes the
    /// identity or the cloud's rules: the settings name no host, or the cloud
    /// answered 401, 403 or 404. Any other 4xx can pass: a 400 is also how a
    /// cloud says that it limits requests or that one is too old.
    pub(crate) fn refused(&self) -> bool {
        match &self.seen {
            Seen::NoDestination => true,
            Seen::CloudRefused(CloudRefusal { status, .. }) => [401, 403, 404].contains(status),
            _ => false,
        }
    }

    /// The plugin's words, quoted, for the server's log.
    pub(crate) fn said(&self) -> String {
        match &self.said {
            Some(words) => format!("\"{}\"", words.0),
            None => "nothing that can be shown".to_string(),
        }
    }

    /// The failure once core has what the broker recorded of the exchange.
    /// The cloud's last answer says more than how the plugin answered core.
    /// The plugin's words stay only when the cloud answered none of its
    /// requests with success: it may hold a live credential otherwise, and
    /// its words could carry it.
    fn after(mut self, answers: &ExchangeAnswers) -> Self {
        let any_success = answers.carried.any_success();
        if let Some(refusal) = &answers.refusal {
            self.seen = Seen::CloudRefused(refusal.clone());
        } else if any_success {
            self.seen = Seen::CloudAnswered;
        }
        if any_success {
            self.said = None;
        }
        // A reason explains a refusal the broker saw, and one that stays: not
        // a rate limit, which may be a 400, nor a cloud that fails.
        if any_success || !self.refused() {
            self.reason = None;
        }
        self
    }
}

/// Core's sentence for `reason`, after "says that": what it means, then what
/// to check and where. It names no id or setting's value.
fn reason_words(reason: StepCredentialRefusalReason) -> &'static str {
    match reason {
        StepCredentialRefusalReason::RoleRefused => {
            "the cloud did not let the identity take its role. Check in the cloud that the role \
             exists, and that its trust rule admits this identity's id and, where the rule names \
             an Environment, this Run's"
        }
        StepCredentialRefusalReason::ProfileNotFound => {
            "the profile in the identity's settings does not exist. Check the profile and the \
             region on the cloud identity's page in Scarab"
        }
        StepCredentialRefusalReason::CaRegistrationNotFound => {
            "the trust anchor in the identity's settings, the cloud's record of Scarab's CA, does \
             not exist. Check the trust anchor and the region on the cloud identity's page in \
             Scarab"
        }
    }
}

/// The most of a plugin's words core keeps, before the `…` that marks a cut.
const MAX_PLUGIN_WORDS_CHARS: usize = 300;
const MAX_PLUGIN_WORDS_BYTES: usize = 600;

/// A plugin's own reason for giving no credential, cleaned: one line of at
/// most [`MAX_PLUGIN_WORDS_CHARS`] characters that a person can read inside
/// quotation marks. [`PluginWords::of`] is the only way to make one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginWords(String);

impl PluginWords {
    /// `raw` cleaned, or `None` when it is empty, holds `exchange_token` or
    /// holds a run that looks like a credential. The whole of `raw` is
    /// checked, before anything is cut, and again once its invisible
    /// characters are gone, since one may split a key.
    fn of(raw: &str, exchange_token: &str) -> Option<Self> {
        let refused = |text: &str| text.contains(exchange_token) || holds_opaque_run(text);
        if refused(raw) {
            return None;
        }
        let visible: String = raw
            .chars()
            .filter(|c| c.is_whitespace() || !is_invisible(*c))
            .collect();
        let line = visible.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() || refused(&line) {
            return None;
        }
        let line = line.replace(['"', '`'], "'");
        let end = line
            .char_indices()
            .take(MAX_PLUGIN_WORDS_CHARS)
            .map(|(at, c)| at + c.len_utf8())
            .take_while(|end| *end <= MAX_PLUGIN_WORDS_BYTES)
            .last()
            .unwrap_or(0);
        Some(Self(if end == line.len() {
            line
        } else {
            format!("{}…", &line[..end])
        }))
    }
}

/// Core's side of an exchange: asks a plugin for a Step's credential.
pub struct StepCredentialExchanger {
    plugins: Arc<dyn PluginStore>,
    exchanges: Arc<dyn StepCredentialExchangeStore>,
    upstream: PluginUpstream,
    clock: Arc<dyn Clock>,
}

impl StepCredentialExchanger {
    /// Reach installations through their Services in `namespace`, the
    /// plugin namespace.
    pub fn new(
        plugins: Arc<dyn PluginStore>,
        exchanges: Arc<dyn StepCredentialExchangeStore>,
        namespace: impl Into<String>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            plugins,
            exchanges,
            upstream: PluginUpstream::new(None, namespace),
            clock,
        }
    }

    /// Reach every installation at `base` instead of its Service (tests).
    pub fn with_upstream_override(mut self, base: impl Into<String>) -> Self {
        self.upstream = PluginUpstream::new(Some(base.into()), "unused");
        self
    }

    /// The installation of `org` named `plugin` when it serves `certificate`
    /// identities now ([`serving`]).
    pub(crate) async fn serving(
        &self,
        org: &str,
        plugin: &str,
    ) -> Result<Result<ServingPlugin, NotServing>, String> {
        serving(self.plugins.as_ref(), org, plugin).await
    }

    /// One exchange for `identity` and `step` with `plugin`: start
    /// it, ask the plugin (waiting at most `answer_within` when it is
    /// given), end it, and check the answer. `Err` says why there is no
    /// credential.
    pub(crate) async fn exchange(
        &self,
        plugin: &ServingPlugin,
        identity: &CloudIdentity,
        step: &CredentialStep,
        answer_within: Option<std::time::Duration>,
    ) -> Result<ExchangedCredential, ExchangeFailure> {
        let installation = &plugin.installation;
        let token_bytes: [u8; 32] = rand::random();
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token_bytes);
        let token_sha256 = exchange_token_sha256(&token);
        let now = self.clock.now().await.0;
        let settings = match identity.service.settings() {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        let destination = signed_destination(plugin, &settings)
            .map_err(|e| ExchangeFailure::new(Seen::NoDestination, e))?;
        let exchange = StepCredentialExchange {
            token_sha256: token_sha256.clone(),
            installation_id: installation.id.clone(),
            identity_id: identity.id.clone(),
            identity_name: identity.name.clone(),
            target: identity.service.target().cloned(),
            step: step.clone(),
            settings: settings.clone(),
            certificate_der: None,
            created_at: now,
            expires_at: now + STEP_CREDENTIAL_EXCHANGE_TTL_MS,
        };
        self.exchanges
            .start_exchange(&exchange, now)
            .await
            .map_err(|e| {
                ExchangeFailure::new(Seen::NotRun, format!("starting the exchange: {e}"))
            })?;
        let request = StepCredentialRequest {
            exchange_token: token,
            identity: StepCredentialIdentity {
                id: identity.id.to_string(),
                name: identity.name.to_string(),
            },
            settings,
            destination,
        };
        let answer = match answer_within {
            Some(limit) => tokio::time::timeout(limit, self.ask(installation, &request))
                .await
                .unwrap_or_else(|_| {
                    Err(ExchangeFailure::new(
                        Seen::PluginLate,
                        format!(
                            "plugin `{}` did not answer the step credential request within {} s",
                            installation.name,
                            limit.as_secs()
                        ),
                    ))
                }),
            None => self.ask(installation, &request).await,
        };
        // Ended whatever the answer: the token must not outlive this call.
        // Without what the broker recorded, core cannot tell whether the
        // plugin holds a credential, so its words are not kept.
        let answers = match self.exchanges.end_exchange(&token_sha256).await {
            Ok(Some(answers)) => answers,
            Ok(None) => {
                return Err(ExchangeFailure::new(
                    Seen::PluginLate,
                    "the exchange expired before the plugin answered",
                ));
            }
            Err(e) => {
                tracing::warn!(error = %e, installation = %installation.id,
                    "step credential: the exchange could not be ended; it expires within a minute");
                return Err(ExchangeFailure::new(
                    Seen::NotRun,
                    format!("ending the exchange: {e}"),
                ));
            }
        };
        let now = self.clock.now().await.0 / 1000;
        answer
            .and_then(|answer| {
                check_answer(&answer, now, &answers.carried)
                    .map_err(|e| ExchangeFailure::new(Seen::NoCloudAnswer, e))
            })
            .map_err(|failure| failure.after(&answers))
    }

    /// `POST /step-credential` to `installation`, and its answer read. The
    /// failure is as the plugin's answer has it: [`Self::exchange`] adds what
    /// the broker saw, and decides whether its words are kept.
    async fn ask(
        &self,
        installation: &PluginInstallation,
        request: &StepCredentialRequest,
    ) -> Result<StepCredentialAnswer, ExchangeFailure> {
        let body = serde_json::to_vec(request)
            .map_err(|e| ExchangeFailure::new(Seen::NotRun, e.to_string()))?;
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let answer = self
            .upstream
            .call(
                Method::POST,
                &installation.id,
                STEP_CREDENTIAL_PATH,
                headers,
                Some(body),
                MAX_ANSWER_BYTES,
            )
            .await
            .map_err(|e| ExchangeFailure::new(Seen::PluginSilent, e))?;
        if answer.status() != StatusCode::OK {
            let refusal = serde_json::from_slice::<StepCredentialRefusal>(answer.body()).ok();
            return Err(ExchangeFailure {
                detail: format!(
                    "plugin `{}` answered the step credential request with {}",
                    installation.name,
                    answer.status()
                ),
                reason: refusal.as_ref().and_then(|r| r.reason),
                said: refusal.and_then(|r| PluginWords::of(&r.error, &request.exchange_token)),
                seen: Seen::NoCloudAnswer,
            });
        }
        serde_json::from_slice(answer.body()).map_err(|e| {
            // Where the JSON error is and its kind, not its text.
            tracing::warn!(installation = %installation.id, line = e.line(), column = e.column(),
                kind = ?e.classify(), "step credential: the plugin's answer could not be read");
            ExchangeFailure::new(
                Seen::NoCloudAnswer,
                format!(
                    "plugin `{}` answered the step credential request in a form core does not \
                     expect: not `{{credential_document, expires_at}}`",
                    installation.name
                ),
            )
        })
    }
}

/// The host the plugin signs its exchange requests for, `None` when its
/// manifest declares no host template: a plugin built before the field
/// existed refuses a request that carries it. The broker resolves the host
/// again, from the settings on the exchange's row, when a request arrives:
/// if an admin binds the connection anew in between, the signature covers
/// another host and the cloud refuses it.
fn signed_destination(
    plugin: &ServingPlugin,
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<String>, String> {
    let Some(registration) = plugin
        .installation
        .manifest
        .step_credential()
        .filter(|r| r.exchange.host.is_some())
    else {
        return Ok(None);
    };
    resolve_exchange_destination(registration, &plugin.exchange_base_url, settings)
        .map(|d| Some(d.authority))
        .map_err(|e| {
            // It may quote the manifest's pattern, which is the plugin's text.
            tracing::warn!(installation = %plugin.installation.id, error = ?e,
                "step credential: the exchange has no destination");
            "the identity's settings give the exchange no destination the plugin's manifest admits"
                .to_string()
        })
}

/// The document of `answer`, when it is base64 of 1 to
/// [`MAX_CREDENTIAL_DOCUMENT_BYTES`] bytes of a JSON object whose every long string
/// is among `carried` (the hashes of those the exchange's passthrough
/// responses carried), and expires after `now` and no more than
/// [`MAX_CREDENTIAL_LIFETIME_SECS`] after it (unix seconds).
fn check_answer(
    answer: &StepCredentialAnswer,
    now: i64,
    carried: &CarriedStrings,
) -> Result<ExchangedCredential, String> {
    let document = base64::engine::general_purpose::STANDARD
        .decode(&answer.credential_document)
        .map_err(|_| "the credential document is not base64".to_string())?;
    if document.is_empty() || document.len() > MAX_CREDENTIAL_DOCUMENT_BYTES {
        return Err(format!(
            "the credential document is {} bytes; it must be 1-{MAX_CREDENTIAL_DOCUMENT_BYTES}",
            document.len()
        ));
    }
    let json: serde_json::Value = serde_json::from_slice(&document)
        .ok()
        .filter(serde_json::Value::is_object)
        .ok_or("the credential document is not a JSON object")?;
    // The count only: the strings are credentials.
    let unseen = carried.unseen_in(&json);
    if unseen > 0 {
        return Err(format!(
            "the credential document holds {unseen} string(s) of {MIN_DOCUMENT_STRING_BYTES} bytes \
             or more that no response of this exchange carried; a plugin returns only what the \
             cloud answered it"
        ));
    }
    if answer.expires_at <= now {
        return Err("the credential document has already expired".into());
    }
    if answer.expires_at > now + MAX_CREDENTIAL_LIFETIME_SECS {
        return Err(format!(
            "the credential document expires more than {} hours from now",
            MAX_CREDENTIAL_LIFETIME_SECS / 3600
        ));
    }
    Ok(ExchangedCredential {
        document,
        expires_at: answer.expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(document: &[u8], expires_at: i64) -> StepCredentialAnswer {
        StepCredentialAnswer {
            credential_document: base64::engine::general_purpose::STANDARD.encode(document),
            expires_at,
        }
    }

    fn none() -> CarriedStrings {
        CarriedStrings::default()
    }

    /// Kills: a throttled or expired exchange given up on as soon as a wrong
    /// role; a wrong role tried as long as a cloud that is down.
    #[test]
    fn only_an_answer_that_stays_no_is_a_refusal() {
        for (status, refused) in [
            (400, false),
            (401, true),
            (403, true),
            (404, true),
            (408, false),
            (429, false),
            (500, false),
        ] {
            let seen = Seen::CloudRefused(CloudRefusal {
                status,
                error_type: None,
            });
            assert_eq!(
                ExchangeFailure::new(seen, "").refused(),
                refused,
                "{status}"
            );
        }
        assert!(ExchangeFailure::new(Seen::NoDestination, "").refused());
        assert!(!ExchangeFailure::new(Seen::PluginSilent, "").refused());
    }

    /// Kills: a reason with no sentence of core's; one shown beside a rate
    /// limit, with no answer of the cloud, or once the plugin may hold a
    /// credential; a reason that changes how long core tries.
    #[test]
    fn a_reason_is_core_words_for_a_refusal_the_broker_saw() {
        use StepCredentialRefusalReason::*;
        let failure = |reason| ExchangeFailure {
            reason: Some(reason),
            ..ExchangeFailure::new(Seen::NoCloudAnswer, "")
        };
        let answers = |status: Option<u16>, carried| ExchangeAnswers {
            carried,
            refusal: status.map(|status| CloudRefusal {
                status,
                error_type: None,
            }),
        };
        for (reason, words) in [
            (RoleRefused, "trust rule admits this identity's id"),
            (ProfileNotFound, "the profile in the identity's settings"),
            (
                CaRegistrationNotFound,
                "the trust anchor in the identity's settings",
            ),
        ] {
            let shown = failure(reason).after(&answers(Some(403), none()));
            let said = shown.seen("cloud");
            assert!(
                said.starts_with("the cloud answered 403. Plugin `cloud` says that "),
                "{said}"
            );
            assert!(said.contains(words), "{said}");
            assert!(shown.refused());
        }
        for status in [Some(400), Some(429), Some(500), None] {
            let said = failure(RoleRefused)
                .after(&answers(status, none()))
                .seen("cloud");
            assert!(!said.contains("says that"), "{status:?}: {said}");
        }
        let session = serde_json::json!({"session": "s3cr3t-from-the-cloud"});
        let carried: CarriedStrings = CarriedStrings::of_response(&session)
            .into_iter()
            .chain([scarab_cloud_identity::ANSWERED_WITH_SUCCESS.to_string()])
            .collect();
        let said = failure(RoleRefused)
            .after(&answers(Some(403), carried))
            .seen("cloud");
        assert_eq!(said, "the cloud answered 403");
    }

    /// Kills: a plugin that returns a credential it got in another
    /// exchange, for another identity, or a document core cannot read.
    #[test]
    fn a_document_holds_only_long_strings_the_exchange_carried() {
        let now = 1_000_000;
        let response = serde_json::json!({"session": {"secret": "s3cr3t-from-the-cloud"}});
        let carried = CarriedStrings::of_response(&response)
            .into_iter()
            .collect::<CarriedStrings>();
        let ok = br#"{"Key":"AKID","Secret":"s3cr3t-from-the-cloud","Version":1}"#;
        assert!(check_answer(&answer(ok, now + 900), now, &carried).is_ok());
        let smuggled = br#"{"Key":"AKID","Secret":"s3cr3t-of-another-identity"}"#;
        let refused = check_answer(&answer(smuggled, now + 900), now, &carried)
            .err()
            .expect("refused");
        assert!(refused.contains("1 string"), "{refused}");
        assert!(
            !refused.contains("another-identity"),
            "the refusal names no value: {refused}"
        );
        assert!(check_answer(&answer(b"not json", now + 900), now, &carried).is_err());
        // JSON, but not an object: a bare string or a list is refused.
        for not_an_object in [&br#""s3cr3t-from-the-cloud""#[..], br#"["x"]"#, b"7"] {
            assert!(check_answer(&answer(not_an_object, now + 900), now, &carried).is_err());
        }
    }

    #[test]
    fn a_document_is_bounded_and_expires_within_twelve_hours() {
        let now = 1_000_000;
        assert!(check_answer(&answer(b"{}", now + 900), now, &none()).is_ok());
        assert!(check_answer(
            &answer(b"{}", now + MAX_CREDENTIAL_LIFETIME_SECS),
            now,
            &none()
        )
        .is_ok());
        assert!(check_answer(&answer(b"{}", now), now, &none()).is_err());
        assert!(check_answer(&answer(b"{}", now - 1), now, &none()).is_err());
        assert!(check_answer(
            &answer(b"{}", now + MAX_CREDENTIAL_LIFETIME_SECS + 1),
            now,
            &none()
        )
        .is_err());
        assert!(check_answer(&answer(b"", now + 900), now, &none()).is_err());
        let big = vec![b'x'; MAX_CREDENTIAL_DOCUMENT_BYTES + 1];
        assert!(check_answer(&answer(&big, now + 900), now, &none()).is_err());
        let not_base64 = StepCredentialAnswer {
            credential_document: "%%%".into(),
            expires_at: now + 900,
        };
        assert!(check_answer(&not_base64, now, &none()).is_err());
    }

    /// A plugin's words as core keeps them, or none. Each row is one thing a
    /// plugin may write.
    ///
    /// Kills: a key or a token kept, whole or split by an invisible
    /// character; text that closes core's quotation marks, adds a line or
    /// hides; text with no bound; a request id or a path dropped with the
    /// keys.
    #[test]
    fn a_plugins_words_are_one_bounded_line_without_a_key() {
        const TOKEN: &str = "exchange-token";
        let row = |raw: &str, kept: Option<&str>| {
            let words = PluginWords::of(raw, TOKEN).map(|w| w.0);
            assert_eq!(words.as_deref(), kept, "{raw:?}");
        };
        let keeps = |raw: &str| row(raw, Some(raw));

        keeps("the role does not trust this anchor (request 7f3a-11)");
        row(
            "  refused:\n\tno such\r\n role  ",
            Some("refused: no such role"),
        );
        row("say \"no\" to `role`", Some("say 'no' to 'role'"));
        row("no\u{202e} su\u{200b}ch role", Some("no such role"));
        row("", None);
        row(" \u{200b}\n\u{feff} ", None);

        // 300 characters are kept, one more is cut.
        let three_hundred = "word ".repeat(59) + "words";
        keeps(&three_hundred);
        row(
            &format!("{three_hundred}x"),
            Some(&format!("{three_hundred}…")),
        );
        // 600 bytes, cut between characters: 85 times 7 bytes, then 3 of 6.
        row(
            &"語語 ".repeat(100),
            Some(&format!("{}語…", "語語 ".repeat(85))),
        );

        // A run that could be a key: 32 of a base64 alphabet without `/`.
        let run = |n: usize| "a".repeat(n);
        keeps(&format!("request {}", run(31)));
        row(&format!("request {}", run(32)), None);
        row(&format!("{}\u{200b}{}", run(20), run(20)), None);
        // Past the cut: the whole of it is checked, not the kept part.
        row(&format!("{three_hundred} {}", run(32)), None);
        row(&format!("sent {TOKEN}, refused"), None);
        row("sent exchange-\u{200b}token, refused", None);

        // Base64 with `/` and base64url: no part between `/`, `-` or `_` is
        // long, and all three kinds of character are there.
        for key in [
            "Kx7pQ2mZ/aV9tR4wL/bN6cY1sHdG3fJ8uE5o",
            "Kx7pQ2mZ-aV9tR4wL_bN6cY1sHdG3fJ8uE5o",
        ] {
            assert!(key.split(['/', '-', '_']).all(|part| part.len() < 32));
            row(&format!("key {key} refused"), None);
        }
        // A path or a name as long has no digit, or one case.
        keeps("no role/engineering/Production/deployments-of-web");
        keeps("no role/engineering/production/deployments-of-web2");
    }
}
