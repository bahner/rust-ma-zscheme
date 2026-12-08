//! IPC protocol between a zscheme frontend and its backend daemon.
//!
//! Wire format: each frame is a big-endian `u32` length prefix followed by a
//! CBOR-encoded `Request` or `Response`. Transport is a per-user Unix domain
//! socket on Unix and a loopback TCP socket on Windows — the daemon owns the
//! single iroh endpoint for the identity, and frontends (REPL / scripts)
//! submit Scheme source for evaluation.
//!
//! Service-specific names live in [`IpcConfig`], so one protocol implementation
//! serves every native host.

#[cfg(windows)]
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(windows)]
use tokio::net::{TcpListener, TcpStream};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

#[cfg(windows)]
pub type IpcListener = TcpListener;
#[cfg(unix)]
pub type IpcListener = UnixListener;
#[cfg(windows)]
pub type IpcStream = TcpStream;
#[cfg(unix)]
pub type IpcStream = UnixStream;

/// Maximum accepted frame size (16 MiB) — guards against corrupt prefixes.
const MAX_FRAME_LEN: u32 = 16 * 1024 * 1024;

/// Default loopback TCP port used for the daemon on Windows.
const DEFAULT_WINDOWS_PORT: u16 = 29_787;

// ── Configuration ──────────────────────────────────────────────────────────

/// Service naming for one daemon's IPC endpoint and log file.
#[derive(Clone, Debug)]
pub struct IpcConfig {
    /// Service name used for the socket and log file (e.g. `zscheme`).
    pub service: String,
    /// Daemon protocol version reported in the hello handshake.
    pub version: String,
    /// Loopback TCP port used on Windows.
    pub windows_port: u16,
}

impl IpcConfig {
    /// Build a configuration for `service`, defaulting the Windows port.
    #[must_use]
    pub fn new(service: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            version: version.into(),
            windows_port: DEFAULT_WINDOWS_PORT,
        }
    }
}

// ── Messages ───────────────────────────────────────────────────────────────

/// Frontend → daemon.
#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Version handshake; must be the first request on a connection.
    Hello { version: String },
    /// Evaluate Scheme source. `isolated` requests a per-connection
    /// environment instead of the shared session environment.
    Eval {
        id: u64,
        source: String,
        isolated: bool,
    },
    /// Liveness check.
    Ping,
    /// Ask the daemon to shut down gracefully.
    Stop,
    /// Re-initialise the shared session environment (all defines dropped).
    Reset,
    /// Serialise the shared session environment to Scheme source.
    DumpEnv,
    /// Report identity and runtime status.
    Status,
}

/// Snapshot of daemon identity and runtime state, returned by
/// [`Request::Status`].
///
/// The field names mirror the ma runtime's `status.json` for the fields that
/// apply to a zscheme host. zscheme has no `/ma/ipfs/0.0.1` service and no
/// entities, so `ipfs_publisher` is `false` and `ipfs_requests` is `0`; the
/// runtime-specific fields (`entity_names`, `runtime`, `source`, `operator`,
/// `process`) are omitted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusInfo {
    /// Bare identity DID (`did:ma:<identifier>`).
    pub did: String,
    /// IPNS path form of the identity (`/ipns/<identifier>`).
    pub ipns: String,
    /// iroh endpoint identifier (hex).
    pub endpoint_id: String,
    /// Seconds since the daemon started.
    pub uptime_secs: u64,
    /// Unix start time in seconds.
    pub started_at: u64,
    /// Always `false`: zscheme exposes no `/ma/ipfs/0.0.1` service.
    pub ipfs_publisher: bool,
    /// Always `0`: zscheme serves no IPFS publish requests.
    pub ipfs_requests: u64,
    /// Daemon version, as reported in the hello handshake.
    pub version: String,
}

/// Daemon → frontend.
#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    /// Handshake reply.
    HelloAck { version: String, did: String },
    /// `(display …)` output produced while evaluating request `id`.
    Display { id: u64, text: String },
    /// Final outcome of request `id`. `Ok(None)` means the result was nil
    /// (nothing to print); `Err` carries a pre-formatted error message.
    EvalResult {
        id: u64,
        outcome: Result<Option<String>, String>,
    },
    /// Reply to `Ping`.
    Pong,
    /// Acknowledgement of `Stop`; the daemon exits after sending this.
    Stopping,
    /// Acknowledgement of `Reset`.
    ResetDone,
    /// Reply to `DumpEnv`: the session environment as Scheme source.
    EnvDump { source: String },
    /// Reply to `Status`: identity and runtime status.
    Status(StatusInfo),
}

// ── Socket endpoint ────────────────────────────────────────────────────────

/// Resolve the per-user daemon socket path for `cfg`.
///
/// Prefers `$XDG_RUNTIME_DIR/<service>.sock`; falls back to
/// `<data dir>/ma/<service>.sock` when no runtime dir is available.
///
/// # Errors
///
/// Returns an error if the home/data directory cannot be resolved or the
/// fallback socket directory cannot be created.
#[cfg(unix)]
pub fn socket_path(cfg: &IpcConfig) -> Result<PathBuf> {
    let base = directories::BaseDirs::new().ok_or_else(|| anyhow!("cannot resolve home dir"))?;
    let name = format!("{}.sock", cfg.service);
    if let Some(runtime) = base.runtime_dir() {
        return Ok(runtime.join(name));
    }
    let dir = base.data_dir().join("ma");
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir.join(name))
}

/// Resolve the Windows loopback daemon address for `cfg`.
#[cfg(windows)]
#[must_use]
pub fn socket_addr(cfg: &IpcConfig) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, cfg.windows_port))
}

/// Human-readable daemon endpoint for logs and errors.
///
/// # Errors
///
/// Returns an error if the Unix socket path cannot be resolved.
#[cfg_attr(windows, allow(clippy::unnecessary_wraps))]
pub fn socket_endpoint(cfg: &IpcConfig) -> Result<String> {
    #[cfg(unix)]
    {
        Ok(socket_path(cfg)?.display().to_string())
    }
    #[cfg(windows)]
    {
        Ok(socket_addr(cfg).to_string())
    }
}

/// Connect to the daemon endpoint.
///
/// # Errors
///
/// Returns an error if the endpoint cannot be resolved or connected.
pub async fn connect_socket(cfg: &IpcConfig) -> Result<IpcStream> {
    #[cfg(unix)]
    {
        let path = socket_path(cfg)?;
        UnixStream::connect(&path)
            .await
            .with_context(|| format!("cannot connect to {}", path.display()))
    }
    #[cfg(windows)]
    {
        let addr = socket_addr(cfg);
        TcpStream::connect(addr)
            .await
            .with_context(|| format!("cannot connect to {addr}"))
    }
}

/// Bind the daemon endpoint.
///
/// # Errors
///
/// Returns an error if the endpoint cannot be resolved or bound.
pub async fn bind_socket(cfg: &IpcConfig) -> Result<IpcListener> {
    #[cfg(unix)]
    {
        let path = socket_path(cfg)?;
        UnixListener::bind(&path).with_context(|| format!("cannot bind {}", path.display()))
    }
    #[cfg(windows)]
    {
        let addr = socket_addr(cfg);
        TcpListener::bind(addr)
            .await
            .with_context(|| format!("cannot bind {addr}"))
    }
}

/// Path to the daemon log file (stdout/stderr of auto-spawned daemons).
///
/// # Errors
///
/// Returns an error if the home/data directory cannot be resolved or the log
/// directory cannot be created.
pub fn daemon_log_path(cfg: &IpcConfig) -> Result<PathBuf> {
    let base = directories::BaseDirs::new().ok_or_else(|| anyhow!("cannot resolve home dir"))?;
    let dir = base.data_dir().join("ma");
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir.join(format!("{}-daemon.log", cfg.service)))
}

// ── Framing ────────────────────────────────────────────────────────────────

/// Write one CBOR frame (length-prefixed) to `writer`.
///
/// # Errors
///
/// Returns an error if CBOR encoding fails, the frame is too large, or writing
/// to the stream fails.
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
    T: Serialize,
{
    let mut buf = Vec::new();
    ciborium::into_writer(msg, &mut buf).context("cbor encode")?;
    let len = u32::try_from(buf.len()).context("frame too large")?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&buf).await?;
    writer.flush().await?;
    Ok(())
}

/// Read one CBOR frame from `reader`. Returns `Ok(None)` on clean EOF.
///
/// # Errors
///
/// Returns an error if reading fails, the frame exceeds the maximum size, or
/// CBOR decoding fails.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncReadExt + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_bytes = [0u8; 4];
    match reader.read_exact(&mut len_bytes).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_bytes);
    if len > MAX_FRAME_LEN {
        return Err(anyhow!("IPC frame too large: {len} bytes"));
    }
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf).await?;
    let msg = ciborium::from_reader(buf.as_slice()).context("cbor decode")?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::{read_frame, write_frame, Request, Response};

    #[cfg(unix)]
    #[test]
    fn service_names_the_socket_and_log_file() {
        use super::{daemon_log_path, socket_path, IpcConfig};
        let cfg = IpcConfig::new("zscheme", "1.2.3");
        let socket = socket_path(&cfg).expect("socket path");
        assert!(
            socket.to_string_lossy().ends_with("zscheme.sock"),
            "unexpected socket path: {}",
            socket.display()
        );
        let log = daemon_log_path(&cfg).expect("log path");
        assert!(
            log.to_string_lossy().ends_with("zscheme-daemon.log"),
            "unexpected log path: {}",
            log.display()
        );
    }

    #[tokio::test]
    async fn cbor_frames_round_trip_over_a_duplex_stream() {
        let (client, server) = tokio::io::duplex(1024);
        let (mut client_read, mut client_write) = tokio::io::split(client);
        let (mut server_read, mut server_write) = tokio::io::split(server);

        write_frame(
            &mut client_write,
            &Request::Eval {
                id: 7,
                source: "(+ 1 2)".to_string(),
                isolated: false,
            },
        )
        .await
        .expect("write request frame");

        let request: Option<Request> = read_frame(&mut server_read)
            .await
            .expect("read request frame");
        let Some(Request::Eval {
            id,
            source,
            isolated,
        }) = request
        else {
            panic!("expected an eval request");
        };
        assert_eq!(id, 7);
        assert_eq!(source, "(+ 1 2)");
        assert!(!isolated);

        write_frame(
            &mut server_write,
            &Response::EvalResult {
                id,
                outcome: Ok(Some("3".to_string())),
            },
        )
        .await
        .expect("write response frame");

        let response: Option<Response> = read_frame(&mut client_read)
            .await
            .expect("read response frame");
        let Some(Response::EvalResult { id, outcome }) = response else {
            panic!("expected an eval result response");
        };
        assert_eq!(id, 7);
        assert_eq!(outcome, Ok(Some("3".to_string())));
    }
}
