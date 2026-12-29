//! What each Step's latest Attempt was given, by name: the launch's record
//! on the Run's event log ([`scarab_engine::StepCredentials`]).

use scarab_engine::StepCredentials;
use serde::Serialize;
use utoipa::ToSchema;

/// The credentials a Step's latest Attempt was launched with. Names only,
/// never a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct StepCredentialsDto {
    /// The secrets, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cloud_identities: Vec<GivenCloudIdentityDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge_token: Option<GivenForgeTokenDto>,
    /// Where its registry credential is from: `secret` (a `REGISTRY_AUTH`
    /// secret), `forge` (the forge's own registry) or `placement_profile`
    /// (the operator's placement config). Other values may follow. Absent
    /// when it got none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry_credential: Option<String>,
}

/// A cloud identity a Step got a credential for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct GivenCloudIdentityDto {
    pub name: String,
    /// The subject of its credentials, which the cloud's own log shows.
    pub id: String,
    /// The identity's target the credential is for. Absent for an identity
    /// with no targets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The identity is usable before approval, and its credential says so
    /// whether or not an approval admitted the Step. Absent when `false`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub usable_before_approval: bool,
}

/// The forge token a Step got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct GivenForgeTokenDto {
    /// The one repository it is for, `<owner>/<name>`.
    pub repository: String,
    /// `read` or `write`: what the Step got, which can be less than its
    /// Pipeline asks for.
    pub access: String,
    /// Made for this launch. `false`: the forge connection's own token.
    pub minted: bool,
}

impl From<StepCredentials> for StepCredentialsDto {
    fn from(given: StepCredentials) -> Self {
        Self {
            secrets: given.secrets,
            cloud_identities: given
                .cloud_identities
                .into_iter()
                .map(|i| GivenCloudIdentityDto {
                    name: i.name,
                    id: i.id,
                    target: i.target,
                    usable_before_approval: i.usable_before_approval,
                })
                .collect(),
            forge_token: given.forge_token.map(|t| GivenForgeTokenDto {
                repository: t.repository,
                access: t.access,
                minted: t.minted,
            }),
            registry_credential: given.registry_credential.map(|r| r.source),
        }
    }
}
