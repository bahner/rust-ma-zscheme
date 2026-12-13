/// Native evaluation context for the zscheme interpreter.
///
/// [`HostCtx`] implements [`ma_zscheme::SchemeCtx`], giving the evaluator
/// access to config, iroh transport, CID fetching, and terminal output.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::{channel::oneshot, future::LocalBoxFuture};
use ma_core::{Did, IpnsPathResolver, KuboDidResolver, Message, SigningKey, INBOX_PROTOCOL_ID};
use ma_zscheme::{
    cbor::decode_reply,
    message::{build_actor_message, build_text_message},
    normalize_actor, parse_actor_command, parse_dot_command, DotOp, DotRegistry, SchemeCtx,
    SchemeErr, SchemeVal, VerifiedCose,
};

// ── Context ────────────────────────────────────────────────────────────────
/// Redirect target for `(display …)` output (daemon mode).
pub type DisplaySink = Box<dyn Fn(&str)>;
/// Shared evaluation context threaded through all recursive eval calls.
pub struct HostCtx {
    /// Path registry — any `DotRegistry` backend (file, in-memory, IPFS, ...).
    pub config: RefCell<Box<dyn DotRegistry>>,
    /// Our own DID (e.g. `did:ma:abc`)
    pub our_did: String,
    /// Ed25519 signing key bytes for outgoing messages.
    pub signing_key_bytes: [u8; 32],
    /// iroh endpoint for sending/receiving messages.
    pub endpoint: tokio::sync::Mutex<Box<dyn ma_core::MaEndpoint>>,
    /// Kubo-backed DID/IPNS resolver for actor endpoints and name lookups.
    pub resolver: Arc<KuboDidResolver>,
    /// Pending reply senders keyed by message id.
    pub reply_senders: RefCell<HashMap<String, oneshot::Sender<Result<SchemeVal, String>>>>,

    /// Inbox for receiving replies.
    pub inbox: RefCell<ma_core::Inbox<Message>>,
    /// Optional display redirect. When set (daemon mode), `(display …)`
    /// output is routed here instead of stdout.
    pub display_sink: RefCell<Option<DisplaySink>>,
}

/// Inputs needed to construct a [`HostCtx`].
pub struct HostCtxInit {
    /// Path registry backend.
    pub config: Box<dyn DotRegistry>,
    /// Our own DID.
    pub our_did: String,
    /// Ed25519 signing key bytes for outgoing messages.
    pub signing_key_bytes: [u8; 32],
    /// iroh endpoint for transport.
    pub endpoint: Box<dyn ma_core::MaEndpoint>,
    /// Kubo-backed DID/IPNS resolver for target lookup.
    pub resolver: Arc<KuboDidResolver>,
    /// Inbox for receiving replies.
    pub inbox: ma_core::Inbox<Message>,
}

// ── Constructor ────────────────────────────────────────────────────────────

impl HostCtx {
    /// Build a shared evaluation context.
    #[must_use]
    pub fn new(init: HostCtxInit) -> Rc<Self> {
        Rc::new(Self {
            config: RefCell::new(init.config),
            our_did: init.our_did,
            signing_key_bytes: init.signing_key_bytes,
            endpoint: tokio::sync::Mutex::new(init.endpoint),
            resolver: init.resolver,
            reply_senders: RefCell::new(HashMap::new()),
            inbox: RefCell::new(init.inbox),
            display_sink: RefCell::new(None),
        })
    }
}

// ── Non-trait methods ──────────────────────────────────────────────────────

impl HostCtx {
    /// Close the iroh endpoint gracefully.
    pub async fn close(&self) {
        self.endpoint.lock().await.close().await;
    }

    /// Redirect `(display …)` output to `sink` (daemon mode), or restore
    /// stdout output with `None`.
    pub fn set_display_sink(&self, sink: Option<DisplaySink>) {
        *self.display_sink.borrow_mut() = sink;
    }

    /// Write config changes through to the registry's durable storage.
    fn persist_config(&self) -> Result<(), SchemeErr> {
        self.config
            .borrow()
            .persist()
            .map_err(|error| SchemeErr::MaError(format!("cannot save config: {error}")))
    }

    /// A bare DID is the whole identity. Outbound messages are never
    /// qualified with a fragment just to name their sender.
    fn identity_signing_key(&self) -> Result<(String, SigningKey), String> {
        bare_identity_signing_key(&self.our_did, self.signing_key_bytes)
    }

    /// Send an actor message to `target#verb(args)` and await the reply.
    async fn do_actor_call(
        &self,
        target: &str,
        verb: &str,
        args: &[SchemeVal],
    ) -> Result<SchemeVal, SchemeErr> {
        let msg_id = self
            .send_actor(target, verb, args)
            .await
            .map_err(SchemeErr::MaError)?;
        let (sender, receiver) = oneshot::channel::<Result<SchemeVal, String>>();
        self.register_reply_sender(msg_id, sender);
        match receiver.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(e)) => Err(SchemeErr::MaError(e)),
            Err(_) => Err(SchemeErr::MaError("reply channel cancelled".to_string())),
        }
    }

    /// Drain the inbox and route replies to waiting `oneshot` senders.
    /// Call periodically from the host's poll loop.
    pub fn poll_replies(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let messages: Vec<Message> = self.inbox.borrow_mut().drain(now);

        for msg in messages {
            let reply_to = match &msg.reply_to {
                Some(id) => id.clone(),
                None => continue,
            };
            let payload = msg.payload();
            let reply_result = decode_reply(&payload);
            if let Some(sender) = self.reply_senders.borrow_mut().remove(&reply_to) {
                let _ = sender.send(reply_result);
            }
        }
    }
}

// ── SchemeCtx implementation ───────────────────────────────────────────────

/// Resolve a host-owned `.my.identity.*` path.
///
/// The identity is session state owned by the daemon, not profile data: only
/// the bare DID is exposed, and the subtree is read-only. This mirrors
/// Operator's `.my.identity.*` contract so the shared avatar layer can read
/// `.my.identity.did` on either host.
fn eval_identity_path(our_did: &str, path: &str, op: &DotOp) -> Result<SchemeVal, SchemeErr> {
    let display = path.replace('/', ".");
    match op {
        DotOp::Get if path == "my/identity/did" => Ok(SchemeVal::Str(our_did.to_string())),
        DotOp::Get if path == "my/identity" => Ok(SchemeVal::List(vec![SchemeVal::Str(
            ".my.identity.did".to_string(),
        )])),
        DotOp::Get => Err(SchemeErr::MaError(format!("no value at .{display}"))),
        DotOp::Set(_) | DotOp::Delete | DotOp::Meta { .. } => Err(SchemeErr::MaError(format!(
            ".{display} is read-only: identity is owned by the host"
        ))),
    }
}

/// Build the identity signing key from the bare DID.
///
/// A bare DID is the whole identity; outbound messages must never mint a
/// fragment merely to name their sender.
fn bare_identity_signing_key(
    our_did: &str,
    signing_key_bytes: [u8; 32],
) -> Result<(String, SigningKey), String> {
    let sender = our_did.to_string();
    let signing_did = Did::try_from(sender.as_str()).map_err(|error| error.to_string())?;
    if !signing_did.is_bare() {
        return Err("host identity DID must be bare".to_string());
    }
    let signing_key = SigningKey::from_private_key_bytes(signing_did, signing_key_bytes)
        .map_err(|error| error.to_string())?;
    Ok((sender, signing_key))
}

impl SchemeCtx for HostCtx {
    // ── Sync ─────────────────────────────────────────────────────────────

    fn epoch(&self) -> Result<i64, String> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
            .map_err(|e| format!("system clock is before the Unix epoch: {e}"))
    }

    fn eval_dot(&self, command: &str) -> Result<SchemeVal, SchemeErr> {
        let (path, op) = parse_dot_command(command)
            .ok_or_else(|| SchemeErr::MaError(format!("bad path command: {command}")))?;

        // The identity subtree is host-owned: expose the DID but never let
        // profile data shadow or overwrite it.
        if path == "my/identity" || path.starts_with("my/identity/") {
            return eval_identity_path(&self.our_did, &path, &op);
        }

        match op {
            DotOp::Get => {
                if let Some(val) = self.config.borrow().get(&path) {
                    Ok(SchemeVal::Str(val))
                } else {
                    let pairs = self.config.borrow().list(&path);
                    if pairs.is_empty() {
                        Err(SchemeErr::MaError(format!(
                            "no value at .{}",
                            path.replace('/', ".")
                        )))
                    } else {
                        Ok(SchemeVal::List(
                            pairs.into_iter().map(|(k, _)| SchemeVal::Str(k)).collect(),
                        ))
                    }
                }
            }
            DotOp::Set(val) => {
                self.config.borrow_mut().set(&path, &val);
                self.persist_config()?;
                Ok(SchemeVal::Nil)
            }
            DotOp::Delete => {
                self.config.borrow_mut().delete_subtree(&path);
                self.persist_config()?;
                Ok(SchemeVal::Nil)
            }
            DotOp::Meta { verb, args } => {
                tracing::warn!(
                    "path meta-verb .{}!{verb} {args}: not yet supported in CLI",
                    path.replace('/', ".")
                );
                Ok(SchemeVal::Nil)
            }
        }
    }

    fn display_output(&self, text: &str) {
        if let Some(sink) = self.display_sink.borrow().as_ref() {
            sink(text);
        } else {
            print!("{text}");
        }
    }

    fn resolve_target(&self, raw: &str) -> Result<String, String> {
        self.config.borrow().resolve_target(raw)
    }

    fn register_reply_sender(
        &self,
        msg_id: String,
        sender: oneshot::Sender<Result<SchemeVal, String>>,
    ) {
        self.reply_senders.borrow_mut().insert(msg_id, sender);
    }

    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; len];
        getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
        Ok(bytes)
    }

    fn sign<'a>(&'a self, value: &'a SchemeVal) -> LocalBoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let did = Did::try_from(self.our_did.as_str()).map_err(|error| error.to_string())?;
            let signing_key = SigningKey::from_private_key_bytes(did, self.signing_key_bytes)
                .map_err(|error| error.to_string())?;
            ma_zscheme::cose::sign_value(&signing_key, &self.our_did, value)
        })
    }

    fn verify<'a>(&'a self, signed: &'a [u8]) -> LocalBoxFuture<'a, Result<VerifiedCose, String>> {
        Box::pin(async move {
            let did = Did::try_from(self.our_did.as_str()).map_err(|error| error.to_string())?;
            let signing_key = SigningKey::from_private_key_bytes(did, self.signing_key_bytes)
                .map_err(|error| error.to_string())?;
            ma_zscheme::cose::verify_value(
                signed,
                Some((&signing_key, &self.our_did)),
                self.resolver.as_ref(),
            )
            .await
        })
    }

    // ── Async ─────────────────────────────────────────────────────────────

    fn fetch_path<'a>(&'a self, path: &'a str) -> LocalBoxFuture<'a, Result<String, String>> {
        let kubo_rpc_url = self.resolver.kubo_url().to_string();
        let path = path.to_string();
        Box::pin(async move {
            let bytes = ma_core::cat_bytes(&kubo_rpc_url, &path)
                .await
                .map_err(|error| error.to_string())?;
            String::from_utf8(bytes).map_err(|error| error.to_string())
        })
    }

    fn fetch_bytes<'a>(&'a self, path: &'a str) -> LocalBoxFuture<'a, Result<Vec<u8>, String>> {
        let kubo_rpc_url = self.resolver.kubo_url().to_string();
        let path = path.to_string();
        Box::pin(async move {
            ma_core::cat_bytes(&kubo_rpc_url, &path)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn resolve_ipns<'a>(&'a self, path: &'a str) -> LocalBoxFuture<'a, Result<String, String>> {
        let resolver = self.resolver.clone();
        let path = path.to_string();
        Box::pin(async move {
            resolver
                .resolve_ipns_path(&path)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn eval_actor<'a>(
        &'a self,
        command: &'a str,
    ) -> LocalBoxFuture<'a, Result<SchemeVal, SchemeErr>> {
        Box::pin(async move {
            let effective = normalize_actor(command);
            let (target, verb, str_args) = {
                let cfg = self.config.borrow();
                parse_actor_command(&effective, &**cfg).map_err(SchemeErr::MaError)?
            };
            let scheme_args: Vec<SchemeVal> = str_args.into_iter().map(SchemeVal::Str).collect();
            self.do_actor_call(&target, &verb, &scheme_args).await
        })
    }

    fn eval_actor_with_vals<'a>(
        &'a self,
        actor: &'a str,
        args: &'a [SchemeVal],
    ) -> LocalBoxFuture<'a, Result<SchemeVal, SchemeErr>> {
        Box::pin(async move {
            let effective = normalize_actor(actor);
            let (target, verb, _) = {
                let cfg = self.config.borrow();
                parse_actor_command(&effective, &**cfg).map_err(SchemeErr::MaError)?
            };
            self.do_actor_call(&target, &verb, args).await
        })
    }

    fn send_actor<'a>(
        &'a self,
        target: &'a str,
        verb: &'a str,
        args: &'a [SchemeVal],
    ) -> LocalBoxFuture<'a, Result<String, String>> {
        if let Err(error) = Did::validate_url(target) {
            return Box::pin(futures::future::ready(Err(error.to_string())));
        }
        let (sender, signing_key) = match self.identity_signing_key() {
            Ok(pair) => pair,
            Err(e) => return Box::pin(futures::future::ready(Err(e))),
        };
        let msg = match build_actor_message(&sender, &signing_key, target, verb, args) {
            Ok(m) => m,
            Err(e) => return Box::pin(futures::future::ready(Err(e))),
        };
        let msg_id = msg.id.clone();
        let resolver = self.resolver.clone();
        let target_owned = target.to_string();
        Box::pin(async move {
            let mut outbox = {
                let endpoint = self.endpoint.lock().await;
                endpoint
                    .outbox(resolver.as_ref(), &target_owned, INBOX_PROTOCOL_ID)
                    .await
                    .map_err(|e| e.to_string())?
            };
            outbox.send(&msg).await.map_err(|e| e.to_string())?;
            Ok(msg_id)
        })
    }

    fn send_text<'a>(
        &'a self,
        target: &'a str,
        body: &'a str,
    ) -> LocalBoxFuture<'a, Result<String, String>> {
        if let Err(error) = Did::validate_url(target) {
            return Box::pin(futures::future::ready(Err(error.to_string())));
        }
        let (sender, signing_key) = match self.identity_signing_key() {
            Ok(pair) => pair,
            Err(e) => return Box::pin(futures::future::ready(Err(e))),
        };
        let msg = match build_text_message(&sender, &signing_key, target, body) {
            Ok(m) => m,
            Err(e) => return Box::pin(futures::future::ready(Err(e))),
        };
        let msg_id = msg.id.clone();
        let resolver = self.resolver.clone();
        let target_owned = target.to_string();
        Box::pin(async move {
            let mut outbox = {
                let endpoint = self.endpoint.lock().await;
                endpoint
                    .outbox(resolver.as_ref(), &target_owned, INBOX_PROTOCOL_ID)
                    .await
                    .map_err(|e| e.to_string())?
            };
            outbox.send(&msg).await.map_err(|e| e.to_string())?;
            Ok(msg_id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{bare_identity_signing_key, eval_identity_path};
    use ma_zscheme::{DotOp, SchemeErr, SchemeVal};

    #[test]
    fn outbound_signing_identity_is_the_bare_did() {
        let ipns = ma_core::ipns_from_secret([7; 32]).expect("ipns identity");
        let did = format!("did:ma:{ipns}");
        let (sender, _key) = bare_identity_signing_key(&did, [9; 32]).expect("signing key");
        assert_eq!(sender, did);
        assert!(!sender.contains('#'));
        assert!(bare_identity_signing_key(&format!("{did}#inbox"), [9; 32]).is_err());
    }

    #[test]
    fn identity_did_comes_from_the_host() {
        let value =
            eval_identity_path("did:ma:abc", "my/identity/did", &DotOp::Get).expect("identity did");
        assert!(matches!(value, SchemeVal::Str(did) if did == "did:ma:abc"));
    }

    #[test]
    fn identity_root_lists_the_did() {
        let value =
            eval_identity_path("did:ma:abc", "my/identity", &DotOp::Get).expect("identity root");
        let SchemeVal::List(items) = value else {
            panic!("expected a list, got {value:?}");
        };
        assert_eq!(items.len(), 1);
        assert!(matches!(&items[0], SchemeVal::Str(key) if key == ".my.identity.did"));
    }

    #[test]
    fn identity_subtree_is_read_only() {
        let ops = [
            DotOp::Set("did:ma:other".to_string()),
            DotOp::Delete,
            DotOp::Meta {
                verb: "flush".to_string(),
                args: String::new(),
            },
        ];
        for op in &ops {
            let error = eval_identity_path("did:ma:abc", "my/identity/did", op)
                .expect_err("write must be refused");
            assert!(
                matches!(&error, SchemeErr::MaError(message) if message.contains("read-only")),
                "{error:?}"
            );
        }
    }

    #[test]
    fn unknown_identity_key_has_no_value() {
        let error = eval_identity_path("did:ma:abc", "my/identity/name", &DotOp::Get)
            .expect_err("unknown key");
        assert!(
            matches!(
                &error,
                SchemeErr::MaError(message)
                    if message.contains("no value at .my.identity.name")
            ),
            "{error:?}"
        );
    }
}
