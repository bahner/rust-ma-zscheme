//! Native MA host, bootstrap, and generic zscheme daemon.
//!
//! This crate supplies the reusable pieces every native `ma-zscheme` host
//! needs: an iroh-backed [`HostCtx`] implementing
//! [`ma_zscheme::SchemeCtx`], DID bootstrap and publication, a line router that
//! distinguishes host dot commands from Scheme source, and a generic
//! single-identity session daemon with its length-prefixed CBOR IPC protocol.
//!
//! Application-specific policy — command-line shape, data registry backend,
//! and the daemon service name — is supplied by the caller.

pub mod bootstrap;
pub mod daemon;
pub mod host;
pub mod ipc;
pub mod line;

pub use bootstrap::{
    bootstrap, gen_headless, spawn_periodic_did_publish, BootstrapOptions, Bootstrapped,
    PublicationHandle,
};
pub use host::{DisplaySink, HostCtx, HostCtxInit};
pub use ipc::IpcConfig;
pub use ma_core::config::MaArgs;
pub use ma_zscheme::Ctx;
