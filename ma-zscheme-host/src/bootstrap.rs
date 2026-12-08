//! Identity bootstrap and DID publication for native zscheme hosts.
//!
//! [`bootstrap`] performs the whole native startup sequence: resolve the
//! config, generate an identity on first use, load and migrate the secret
//! bundle, open the iroh endpoint, publish the DID document, and build the
//! shared [`HostCtx`]. Host-specific policy is passed in through
//! [`BootstrapOptions`].

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use ma_core::config::{Config, MaArgs, SecretBundle};
use ma_core::ipfs::{DidDocumentPublishOptions, IpfsDidPublisher, RemotePinOptions};
use ma_core::{KuboDidResolver, MaExtension, INBOX_PROTOCOL_ID};
use ma_zscheme::DotRegistry;
use time::{format_description::well_known::Rfc3339, Date, OffsetDateTime, UtcOffset};
use tracing::{info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::host::{HostCtx, HostCtxInit};

/// How often the daemon re-signs and republishes its DID document.
const DID_REPUBLISH_INTERVAL: Duration = Duration::from_hours(1);

// ── Public types ───────────────────────────────────────────────────────────

/// Host-specific naming and retention policy for [`bootstrap`].
#[derive(Clone, Debug)]
pub struct BootstrapOptions<'a> {
    /// Slug used for config paths and log messages (e.g. `zscheme`).
    pub slug: &'static str,
    /// Prefix for the daily remote-pin name (e.g. `ma-zscheme`).
    pub pin_prefix: &'a str,
    /// Prefix for deterministic Kubo key names (e.g. `zscheme`).
    pub key_parts_prefix: &'a str,
    /// Kind recorded in the published DID document (e.g. `agent`).
    pub kind: &'a str,
    /// Keep the secret bundle for periodic DID republication.
    pub retain_publication: bool,
}

/// A bootstrapped identity ready to serve.
pub struct Bootstrapped {
    /// Shared evaluation context bound to the new endpoint.
    pub ctx: Rc<HostCtx>,
    /// The identity's bare DID.
    pub our_did: String,
    /// Publication key material, when retention was requested.
    pub publication: Option<PublicationHandle>,
}

/// Retained key material and naming for periodic DID republication.
///
/// Created by [`bootstrap`] when [`BootstrapOptions::retain_publication`] is
/// set, and consumed by [`spawn_periodic_did_publish`].
pub struct PublicationHandle {
    config: Config,
    ma_ext: MaExtension,
    secrets: SecretBundle,
    pin_prefix: String,
    key_parts_prefix: String,
}

// ── Bootstrap ──────────────────────────────────────────────────────────────

/// Build a native host identity and its evaluation context.
///
/// On first use an identity is generated in the same way the CLI's
/// `--gen-headless-config` does. The secret bundle is loaded through
/// [`load_secret_bundle`], which canonicalises a legacy fractional
/// `created_at` and persists the migrated bundle.
///
/// Concurrent processes are serialised by an advisory lock on
/// `<config>.lock`, held across config load, identity generation and bundle
/// loading.
///
/// # Errors
///
/// Returns an error if the config cannot be resolved, identity generation or
/// secret-bundle loading fails, the iroh endpoint cannot be created, or the
/// DID document cannot be published.
pub async fn bootstrap(
    ma_args: &MaArgs,
    options: BootstrapOptions<'_>,
    config: Box<dyn DotRegistry>,
) -> Result<Bootstrapped> {
    let slug = options.slug;

    // Hold an advisory identity lock across config load, first-use generation,
    // and the legacy `created_at` migration rewrite. Concurrent daemons must
    // not generate competing identities, and neither may observe the other's
    // half-written config or bundle.
    let config_path = config_path_from_args(ma_args, slug)?;
    let identity_lock = IdentityLock::acquire(&config_path)?;

    let core_config = Config::from_args(ma_args, slug)?;
    let bundle_path = core_config.effective_secret_bundle()?;

    let core_config = if bundle_path.exists() {
        core_config
    } else {
        warn!("No {slug} identity found — generating a new one.");
        Config::gen_headless(ma_args, slug)?;
        Config::from_args(ma_args, slug)?
    };

    let mut secrets = load_secret_bundle(&core_config, options.slug)?;
    drop(identity_lock);
    let publication_secrets = options.retain_publication.then(|| secrets.clone());
    let resolver = Arc::new(KuboDidResolver::new(core_config.kubo_rpc_url.clone()));

    // ── iroh endpoint ───────────────────────────────────────────────────────
    let mut endpoint = ma_core::new_ma_endpoint(
        secrets.iroh_secret_key,
        secrets.encryption_key()?,
        resolver.clone(),
        true,
    )
    .await?;
    let inbox = endpoint.service(INBOX_PROTOCOL_ID);

    // ── DID document ────────────────────────────────────────────────────────
    let ma_ext = endpoint.ma_extension().kind(options.kind);
    let our_document = secrets
        .build_document(ma_ext.clone())
        .context("failed to build DID document")?;
    let our_did = our_document.id.clone();
    info!(did = %our_did, "{slug} identity ready");

    publish_did_document(
        &core_config,
        &our_document,
        &secrets.ipns_secret_key,
        options.pin_prefix,
        options.key_parts_prefix,
    )
    .await?;

    // Zeroize key material we no longer need. Daemon mode retains its separate
    // publication bundle so it can re-sign the current document periodically.
    secrets.ipns_secret_key.zeroize();

    // All IPFS reads go through the local Kubo RPC endpoint.
    let signing_key_bytes = secrets.did_signing_key;

    let ctx = HostCtx::new(HostCtxInit {
        config,
        our_did: our_did.clone(),
        signing_key_bytes,
        endpoint,
        resolver,
        inbox,
    });

    // Zeroize signing key copy from secrets after it has been stored in ctx.
    secrets.did_signing_key.zeroize();

    let publication = publication_secrets.map(|secrets| PublicationHandle {
        config: core_config,
        ma_ext,
        secrets,
        pin_prefix: options.pin_prefix.to_string(),
        key_parts_prefix: options.key_parts_prefix.to_string(),
    });

    Ok(Bootstrapped {
        ctx,
        our_did,
        publication,
    })
}

/// Generate a fresh headless identity for `slug` and exit.
///
/// Thin wrapper over [`ma_core::config::Config::gen_headless`] that takes the
/// same identity lock as [`bootstrap`], so it cannot race a starting daemon.
///
/// # Errors
///
/// Returns an error if the config path cannot be resolved, the identity lock
/// cannot be opened, or `Config::gen_headless` fails.
pub fn gen_headless(ma_args: &MaArgs, slug: &'static str) -> Result<()> {
    let config_path = config_path_from_args(ma_args, slug)?;
    let _identity_lock = IdentityLock::acquire(&config_path)?;
    Ok(Config::gen_headless(ma_args, slug)?)
}

/// Spawn the hourly DID document republication loop.
///
/// The first tick happens after one interval, matching the CLI daemon.
pub fn spawn_periodic_did_publish(handle: PublicationHandle) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(DID_REPUBLISH_INTERVAL);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let result = handle
                .secrets
                .build_document(handle.ma_ext.clone())
                .map_err(anyhow::Error::from);
            match result {
                Ok(document) => {
                    if let Err(error) = publish_did_document(
                        &handle.config,
                        &document,
                        &handle.secrets.ipns_secret_key,
                        &handle.pin_prefix,
                        &handle.key_parts_prefix,
                    )
                    .await
                    {
                        warn!(
                            error = %format!("{error:#}"),
                            "periodic DID publication failed"
                        );
                    }
                }
                Err(error) => {
                    warn!(
                        error = %format!("{error:#}"),
                        "periodic DID document build failed"
                    );
                }
            }
        }
    });
}

// ── Identity lock ──────────────────────────────────────────────────────────

/// Serialise identity bootstrap across processes for one config file.
///
/// An exclusive advisory lock is held on `<config>.lock` while the config is
/// read, a missing identity is generated, and the bundle is loaded (including
/// the migration rewrite). The OS releases the lock when the holder exits, so
/// a crashed daemon cannot leave a stale lock behind. The lock file itself is
/// deliberately left on disk; deleting it would break mutual exclusion for a
/// process that still holds it open.
struct IdentityLock {
    _file: File,
}

impl IdentityLock {
    /// Block until this process holds the identity lock for `config_path`.
    ///
    /// Returns `Ok(None)` when the lock file cannot be created — for example a
    /// read-only config directory — and bootstrap continues unserialised rather
    /// than refusing to start.
    fn acquire(config_path: &Path) -> Result<Option<Self>> {
        let lock_path = identity_lock_path(config_path);
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                warn!(
                    path = %lock_path.display(),
                    error = %error,
                    "cannot create identity lock — continuing without it"
                );
                return Ok(None);
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot open identity lock {}", lock_path.display()));
            }
        };
        file.lock()
            .with_context(|| format!("cannot lock {}", lock_path.display()))?;
        Ok(Some(Self { _file: file }))
    }
}

/// `<config>.lock`, e.g. `zscheme.yaml.lock`.
fn identity_lock_path(config_path: &Path) -> PathBuf {
    let mut path = config_path.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

/// Resolve the config path selected by CLI flags, before any YAML is read.
fn config_path_from_args(ma_args: &MaArgs, default_slug: &str) -> Result<PathBuf> {
    if let Some(ref path) = ma_args.config {
        return Ok(path.clone());
    }
    let slug = ma_args.slug.as_deref().unwrap_or(default_slug);
    Ok(ma_core::config::default_config_path(slug)?)
}

// ── Helpers ────────────────────────────────────────────────────────────────

/// Load and migrate the secret bundle for `config`.
///
/// Legacy fractional `created_at` values are canonicalised to RFC 3339 UTC
/// whole-second form and the migrated bundle is written back.
///
/// # Errors
///
/// Returns an error if the passphrase is missing, the bundle cannot be loaded
/// or saved, or its `created_at` cannot be canonicalised.
pub fn load_secret_bundle(config: &Config, slug: &str) -> Result<SecretBundle> {
    let passphrase = config.secret_bundle_passphrase.as_deref().ok_or_else(|| {
        anyhow!(
            "secret_bundle_passphrase is required (set MA_SECRET_BUNDLE_PASSPHRASE or add it to {slug}.yaml)"
        )
    })?;
    let bundle_path = config.effective_secret_bundle()?;
    let mut bundle = SecretBundle::load(&bundle_path, passphrase).map_err(|error| {
        if matches!(
            &error,
            ma_core::Error::Secrets(message) if message.contains("'did_encryption'")
        ) {
            anyhow!(
                "failed to load secret bundle from {}: {error}\n\
                 hint: bundles written by ma-core 0.16 or earlier carry a 32-byte \
                 did_encryption key; ma-core 0.17+ requires a 64-byte ML-KEM-768 seed and \
                 cannot read them. The identity cannot be migrated; move the bundle aside \
                 to generate a new one.",
                bundle_path.display()
            )
        } else {
            anyhow::Error::new(error).context(format!(
                "failed to load secret bundle from {}",
                bundle_path.display()
            ))
        }
    })?;
    let canonical_created_at = canonicalise_created_at(&bundle.created_at)?;
    if canonical_created_at != bundle.created_at {
        bundle.created_at = canonical_created_at;
        bundle.save(&bundle_path, passphrase).with_context(|| {
            format!(
                "failed to persist migrated secret bundle to {}",
                bundle_path.display()
            )
        })?;
    }
    Ok(bundle)
}

/// Canonicalise a timestamp to RFC 3339 UTC whole-second form.
///
/// # Errors
///
/// Returns an error if the input is not RFC 3339 or cannot be reformatted.
pub fn canonicalise_created_at(value: &str) -> Result<String> {
    OffsetDateTime::parse(value, &Rfc3339)
        .context("invalid secret bundle created_at")?
        .to_offset(UtcOffset::UTC)
        .replace_nanosecond(0)
        .context("invalid secret bundle created_at")?
        .format(&Rfc3339)
        .context("format secret bundle created_at")
}

/// Publish the current DID document and retain one named archive pin per UTC
/// day.
async fn publish_did_document(
    config: &Config,
    document: &ma_core::Document,
    ipns_secret_key: &[u8; 32],
    pin_prefix: &str,
    key_parts_prefix: &str,
) -> Result<()> {
    document
        .validate()
        .context("DID document failed validation before publication")?;
    document
        .verify()
        .context("DID document proof failed verification before publication")?;
    let document_cbor = document
        .encode()
        .context("failed to encode DID document for publication")?;
    let publisher = IpfsDidPublisher::new(&config.kubo_rpc_url)
        .with_context(|| format!("invalid kubo_rpc_url: {}", config.kubo_rpc_url))?;
    publisher
        .wait_until_ready(10)
        .await
        .context("Kubo RPC is not reachable for DID publication")?;

    let daily_pin_name = daily_did_pin_name(pin_prefix, &config.slug, &document.id, today_utc());
    let remote_pin = config
        .remote_pin_config_with_default_name(&daily_pin_name)
        .context("remote DID pinning is misconfigured")?
        .map(|remote| RemotePinOptions {
            service: remote.service,
            // DID archive naming is fixed so repeated publishes retain one
            // document per day locally and on the configured remote service.
            name: daily_pin_name.clone(),
        });
    let options = DidDocumentPublishOptions {
        key_parts: vec![key_parts_prefix.to_string(), config.slug.clone()],
        remote_pin,
        overwrite: true,
        ..DidDocumentPublishOptions::default()
    };

    let publication = publisher
        .publish_document(
            document_cbor,
            Zeroizing::new(ipns_secret_key.to_vec()),
            options,
        )
        .await
        .context("failed to publish DID document")?;
    info!(
        did = %document.id,
        cid = %publication.cid,
        key = %publication.key_name,
        archive_pin = %daily_pin_name,
        "{} DID document published",
        config.slug
    );
    Ok(())
}

/// Build the deterministic daily archive-pin name for `date`.
///
/// The layout preserves the documented `ma-zscheme-<slug>-<blake3>-YYYY-MM-DD`
/// form so existing daily archive pins keep their names.
fn daily_did_pin_name(pin_prefix: &str, slug: &str, did: &str, date: Date) -> String {
    let digest = blake3::hash(did.as_bytes()).to_hex();
    format!(
        "{pin_prefix}-{slug}-{}-{:04}-{:02}-{:02}",
        &digest[..16],
        date.year(),
        u8::from(date.month()),
        date.day(),
    )
}

fn today_utc() -> Date {
    OffsetDateTime::now_utc().date()
}

#[cfg(test)]
mod tests {
    use super::{canonicalise_created_at, daily_did_pin_name, identity_lock_path, IdentityLock};
    use std::fs::File;
    use time::{Date, Month};

    #[test]
    fn canonicalises_legacy_fractional_created_at() {
        assert_eq!(
            canonicalise_created_at("2026-07-19T19:45:24.489Z").expect("canonicalise"),
            "2026-07-19T19:45:24Z"
        );
    }

    #[test]
    fn daily_pin_name_is_deterministic() {
        let date = Date::from_calendar_date(2026, Month::July, 19).expect("valid date");
        let digest = blake3::hash(b"did:ma:test").to_hex();
        assert_eq!(
            daily_did_pin_name("ma-zscheme", "zscheme", "did:ma:test", date),
            format!("ma-zscheme-zscheme-{}-2026-07-19", &digest[..16])
        );
    }

    #[test]
    fn identity_lock_serialises_competing_handles() {
        let dir =
            std::env::temp_dir().join(format!("ma-zscheme-identity-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config = dir.join("zscheme.yaml");

        let held = IdentityLock::acquire(&config)
            .expect("acquire identity lock")
            .expect("lock file is writable");
        {
            let probe = File::open(identity_lock_path(&config)).expect("open lock file");
            assert!(
                probe.try_lock().is_err(),
                "a second handle must not hold the identity lock"
            );
        }

        drop(held);
        {
            let probe = File::open(identity_lock_path(&config)).expect("open lock file");
            assert!(
                probe.try_lock().is_ok(),
                "dropping the guard must release the identity lock"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }
}
