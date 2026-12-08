//! A launch intent's outbox claim: which replica polls it, and when.
//!
//! - [`replica`]: a claim held through a long poll keeps one driver per
//!   intent (git-bug 068cc0b).
//! - [`wakes`]: an attempt wake or a `Settling` poll shortens only this
//!   replica's own claim, and only while it drives none (GH 287).

mod replica;
mod wakes;
