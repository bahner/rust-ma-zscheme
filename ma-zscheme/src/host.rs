/// `SchemeCtx` — host interface for the ma-zscheme evaluator.
///
/// Implement this trait on your platform-specific context type to give the
/// evaluator access to config, transport, and I/O.  The trait uses
/// `LocalBoxFuture` for all async methods so it is compatible with both
/// `dyn Trait` dynamic dispatch and both native (tokio `LocalSet`) and WASM
/// (browser event loop) runtimes.
use std::rc::Rc;

use futures::{channel::oneshot, future::LocalBoxFuture};

use crate::eval::SchemeErr;
use crate::value::SchemeVal;

/// A COSE object verified by the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCose {
    /// The entity the host attests signed the object.
    pub issuer: String,
    /// The signed inner data bytes.
    pub data: Vec<u8>,
}

/// Host interface threaded through every recursive eval call.
pub trait SchemeCtx {
    // ── Synchronous methods ───────────────────────────────────────────────

    /// Evaluate a ma local config path and return the result as a `SchemeVal`.
    ///
    /// Handles get (`.my.path`), set (`.my.path: value`),
    /// delete (`.my.path:`), and meta-verbs (`.my.path!verb args`).
    /// Only ever called for local roots (`.my`, `.ctx`) — `/ipfs`, `/ipns`,
    /// `/ipld` are routed to [`fetch_path`][Self::fetch_path] instead.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the path command is invalid or the host refuses it.
    fn eval_dot(&self, command: &str) -> Result<SchemeVal, SchemeErr>;

    /// Write `text` to the host output channel (terminal line, browser span, …).
    fn display_output(&self, text: &str);

    /// Resolve an actor target (`@alias` or bare DID) to its full DID form.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the alias is unknown or the input is not a valid DID.
    fn resolve_target(&self, raw: &str) -> Result<String, String>;

    /// Register a oneshot `sender` so the poll loop can deliver the reply
    /// for the message identified by `msg_id`.
    fn register_reply_sender(
        &self,
        msg_id: String,
        sender: oneshot::Sender<Result<SchemeVal, String>>,
    );

    /// Return the host's wall clock as Unix seconds.
    ///
    /// Intents and other expiring statements need an absolute time. Hosts MUST
    /// use a real wall clock, never a monotonic counter or a fixed value.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the host has no usable wall clock.
    fn epoch(&self) -> Result<i64, String> {
        Err("wall-clock time is not supported by this host".to_string())
    }

    /// Fill `len` bytes from the host's cryptographically secure random source.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the host cannot provide secure random bytes.
    fn random_bytes(&self, _len: usize) -> Result<Vec<u8>, String> {
        Err("secure random bytes are not supported by this host".to_string())
    }

    /// Sign a Scheme value with the host's identity key.
    ///
    /// Hosts should sign `SchemeVal::Bytes` as-is and CBOR-encode other values
    /// before signing. The returned bytes are a tagged `COSE_Sign1` object.
    fn sign<'a>(&'a self, _value: &'a SchemeVal) -> LocalBoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async { Err("object signing is not supported by this host".to_string()) })
    }

    /// Verify a tagged or untagged `COSE_Sign1` object and return its issuer and
    /// inner data. Hosts resolve the signer DID and enforce the issuer binding.
    fn verify<'a>(&'a self, _signed: &'a [u8]) -> LocalBoxFuture<'a, Result<VerifiedCose, String>> {
        Box::pin(async { Err("object verification is not supported by this host".to_string()) })
    }

    // ── Asynchronous methods ──────────────────────────────────────────────

    /// Fetch the UTF-8 text content of a `/ipfs/<cid>`, `/ipns/<key>`,
    /// `/ipld/<cid>` path, or a bare `did:ma:` DID.
    fn fetch_path<'a>(&'a self, path: &'a str) -> LocalBoxFuture<'a, Result<String, String>>;

    /// Fetch the raw bytes at a content-addressed path.
    fn fetch_bytes<'a>(&'a self, _path: &'a str) -> LocalBoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async { Err("binary content fetching is not supported by this host".to_string()) })
    }

    /// Resolve an `/ipns/<name>` reference to its current `/ipfs/<cid>` path
    /// without fetching the referenced content.
    fn resolve_ipns<'a>(&'a self, _path: &'a str) -> LocalBoxFuture<'a, Result<String, String>> {
        Box::pin(async { Err("IPNS name resolution is not supported by this host".to_string()) })
    }

    /// Dispatch a fully-formed ma actor command and await the reply.
    ///
    /// `cmd` is a raw command string such as `@alias#frag:verb arg` or
    /// `did:ma:…#frag:verb arg`.
    fn eval_actor<'a>(&'a self, cmd: &'a str) -> LocalBoxFuture<'a, Result<SchemeVal, SchemeErr>>;

    /// Dispatch an actor call with already-evaluated `SchemeVal` arguments.
    /// Hosts MUST preserve list and string-keyed map structure when encoding
    /// these values to CBOR.
    ///
    /// `actor` is `@alias#frag:verb` or a DID string — no inline args.
    fn eval_actor_with_vals<'a>(
        &'a self,
        actor: &'a str,
        args: &'a [SchemeVal],
    ) -> LocalBoxFuture<'a, Result<SchemeVal, SchemeErr>>;

    /// Send an actor message to `target` and return the message id for reply
    /// correlation via `register_reply_sender`.
    fn send_actor<'a>(
        &'a self,
        target: &'a str,
        verb: &'a str,
        args: &'a [SchemeVal],
    ) -> LocalBoxFuture<'a, Result<String, String>>;

    /// Send a plain-text inbox message (fire-and-forget) and return the
    /// message id.
    fn send_text<'a>(
        &'a self,
        target: &'a str,
        body: &'a str,
    ) -> LocalBoxFuture<'a, Result<String, String>>;
}

/// Reference-counted host context threaded through evaluation.
/// `Rc` (not `Arc`) because both tokio `LocalSet` and WASM are single-threaded.
pub type Ctx = Rc<dyn SchemeCtx>;
