//! The Plugin endpoints (ADR-0072, ADR-0086): the org-admin API for
//! installations ([`admin`]), the endpoint extension point ([`endpoint`]),
//! framed Plugin UI ([`frame`]), the OAuth authorization server
//! ([`oauth_server`]), and, on the broker
//! listener, the gate API ([`gates`]) and the PluginApi middleware
//! ([`api`]). What they decide with is [`crate::plugin`].

pub mod admin;
pub mod api;
pub mod endpoint;
pub mod frame;
pub mod gates;
pub mod oauth_server;
