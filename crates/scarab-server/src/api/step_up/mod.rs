//! The step-up endpoints (ADR-0073) and the guard middleware on every route:
//! the passkey ceremonies ([`ceremony`]), the StepUpConfirmationRequest a
//! human confirms ([`requests`]), the OrgSecurityEventLog API ([`events`]),
//! an Owner's passkey reset ([`admin`]) and the guard ([`guard`]). What they
//! decide with is [`crate::step_up`].

pub mod admin;
pub mod ceremony;
pub mod events;
pub mod guard;
pub mod requests;
