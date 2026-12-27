//! TeraBox client core: wire protocol, sessions, drive operations, errors.
//!
//! Designed as a published 0.x crate: the public surface below is the whole API, and CLI
//! concerns never leak in here.

/// The stop signal a transfer run is cancelled through (see `ops::get_with_progress` and its
/// siblings). Re-exported so every face names one type without taking its own tokio-util
/// dependency: the token is part of the ops API, not an implementation detail of it.
pub use tokio_util::sync::CancellationToken;

pub mod cache;
pub mod cap;
pub mod captcha;
pub mod config;
pub mod digest;
pub mod drive;
pub mod error;
pub mod fmt;
pub mod ops;
pub mod progress;
pub mod secrets;
pub mod session;
pub mod share;
pub mod transfer;
pub mod upload;
pub mod wire;
