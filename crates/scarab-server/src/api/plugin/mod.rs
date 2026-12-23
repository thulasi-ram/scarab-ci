//! The Plugin endpoints (ADR-0072, ADR-0086): the org-admin API for
//! installations ([`admin`]) and their readable addresses ([`addresses`]), the
//! endpoint extension point ([`endpoint`]),
//! framed Plugin UI ([`frame`]), the OAuth authorization server
//! ([`oauth_server`]), and, on the broker
//! listener, the gate API ([`gates`]), the PluginApi middleware
//! ([`api`]) and the step credential sign route ([`step_credential`]). What they decide with is [`crate::plugin`].

pub mod addresses;
pub mod admin;
pub mod api;
pub mod endpoint;
pub mod frame;
pub mod gates;
pub mod oauth_server;
pub mod step_credential;
