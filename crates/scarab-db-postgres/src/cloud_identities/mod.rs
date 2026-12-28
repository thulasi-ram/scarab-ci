//! The stores of cloud identities (ADR-0090).

/// `StepCredentialExchangeStore`: open step credential exchanges, by the
/// SHA-256 of their token.
mod exchanges;
/// `CloudIdentityStore`: cloud identities by scope.
mod store;
