//! Generic zscheme session daemon.
//!
//! Owns the single iroh endpoint for the user's identity and evaluates
//! Scheme source submitted by frontend clients over the host's IPC socket.
//! This guarantees exactly one iroh `NodeId` per identity regardless of how
//! many concurrent frontends are running.
//!
//! Evaluations are serialised FIFO across all connections (the Scheme
//! environment is single-threaded by design). Each `Eval` request streams
//! `Display` events back to its originating client, followed by a final
//! `EvalResult`.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use ma_zscheme::{
    dump_env_source, eval_source, eval_source_in, get_env, init_session_env, Ctx, Env, SchemeErr,
    SchemeVal,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::sync::Notify;
use tokio::task::spawn_local;
use tracing::{info, warn};

use crate::host::HostCtx;
use crate::ipc::{
    bind_socket, connect_socket, read_frame, socket_endpoint, write_frame, IpcConfig, IpcListener,
    IpcStream, Request, Response, StatusInfo,
};
use crate::line::{eval_dot_line, is_dot_command_line};

/// Run the daemon accept loop. Assumes the caller already built the full
/// [`HostCtx`] (endpoint, inbox, config) and started the reply poll loop.
///
/// If another daemon is running it is asked to stop first (takeover).
/// `img`, when given, is a session-image file: it is evaluated into the
/// shared environment at startup (if it exists) and rewritten on shutdown.
///
/// Returns when a client sends `Stop` or the process receives
/// SIGINT/SIGTERM. The caller is responsible for closing the endpoint.
///
/// # Errors
///
/// Returns an error if the daemon socket cannot be claimed or bound, signal
/// handlers cannot be installed, or startup image access fails.
pub async fn run(ctx: Rc<HostCtx>, cfg: IpcConfig, img: Option<PathBuf>) -> Result<()> {
    claim_socket(&cfg).await?;
    let started_at = unix_now();

    if let Some(ref img_path) = img {
        if img_path.exists() {
            let source = std::fs::read_to_string(img_path)
                .with_context(|| format!("cannot read image {}", img_path.display()))?;
            let scheme_ctx: Ctx = ctx.clone();
            match eval_source(&source, scheme_ctx).await {
                Ok(_) => info!(img = %img_path.display(), "session image loaded"),
                Err(e) => warn!(img = %img_path.display(), "session image failed: {e}"),
            }
        }
    }

    let listener: IpcListener = bind_socket(&cfg).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = crate::ipc::socket_path(&cfg)?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    info!(
        socket = %socket_endpoint(&cfg)?,
        did = %ctx.our_did,
        service = %cfg.service,
        "daemon listening"
    );

    let stop = Rc::new(Notify::new());
    let eval_lock = Rc::new(tokio::sync::Mutex::new(()));

    let mut terminate = Box::pin(wait_for_terminate_signal());

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let ctx = ctx.clone();
                        let cfg = cfg.clone();
                        let stop = stop.clone();
                        let eval_lock = eval_lock.clone();
                        spawn_local(async move {
                            if let Err(e) = handle_conn(stream, ctx, cfg, eval_lock, stop, started_at).await {
                                warn!("connection error: {e}");
                            }
                        });
                    }
                    Err(e) => warn!("accept error: {e}"),
                }
            }
            () = stop.notified() => {
                info!("stop requested — shutting down");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("SIGINT — shutting down");
                break;
            }
            result = &mut terminate => {
                result?;
                info!("SIGTERM — shutting down");
                break;
            }
        }
    }

    #[cfg(unix)]
    let path = crate::ipc::socket_path(&cfg)?;
    #[cfg(unix)]
    let _ = std::fs::remove_file(&path);

    // Persist the session image on clean shutdown.
    if let Some(ref img_path) = img {
        let source = dump_env_source(&get_env());
        match std::fs::write(img_path, source) {
            Ok(()) => info!(img = %img_path.display(), "session image saved"),
            Err(e) => warn!(img = %img_path.display(), "cannot save session image: {e}"),
        }
    }
    Ok(())
}

/// Take over the socket: ask a live daemon to stop, then remove the file.
async fn claim_socket(cfg: &IpcConfig) -> Result<()> {
    #[cfg(unix)]
    let path = crate::ipc::socket_path(cfg)?;

    #[cfg(unix)]
    if !path.exists() {
        return Ok(());
    }

    if let Ok(mut stream) = connect_socket(cfg).await {
        info!("asking the running daemon to stop");
        write_frame(&mut stream, &Request::Stop).await?;
        while let Some(resp) = read_frame::<_, Response>(&mut stream).await? {
            if matches!(resp, Response::Stopping) {
                break;
            }
        }
        // Wait for the old daemon to release the socket.
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            #[cfg(unix)]
            if !path.exists() {
                return Ok(());
            }
        }
        if connect_socket(cfg).await.is_ok() {
            return Err(anyhow!(
                "running daemon did not release {} — kill it manually",
                socket_endpoint(cfg)?
            ));
        }
    }

    #[cfg(unix)]
    std::fs::remove_file(&path)
        .with_context(|| format!("cannot remove stale socket {}", path.display()))?;
    Ok(())
}

async fn wait_for_terminate_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("cannot install SIGTERM handler")?;
        sigterm.recv().await;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::future::pending::<()>().await;
        Ok(())
    }
}

// ── Connection handling ────────────────────────────────────────────────────

async fn handle_conn(
    stream: IpcStream,
    ctx: Rc<HostCtx>,
    cfg: IpcConfig,
    eval_lock: Rc<tokio::sync::Mutex<()>>,
    stop: Rc<Notify>,
    started_at: u64,
) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();

    // Writer task: everything (results + streamed display events) goes
    // through one channel so frames never interleave mid-write.
    let (tx, mut rx) = unbounded_channel::<Response>();
    let writer_task = spawn_local(async move {
        while let Some(resp) = rx.recv().await {
            if write_frame(&mut writer, &resp).await.is_err() {
                break;
            }
        }
    });

    // Per-connection environment for isolated evals (lazy).
    let mut isolated_env: Option<Env> = None;

    while let Some(req) = read_frame::<_, Request>(&mut reader).await? {
        match req {
            Request::Hello { version } => {
                if version != cfg.version {
                    warn!(
                        client = %version,
                        daemon = %cfg.version,
                        "client/daemon version mismatch"
                    );
                }
                let _ = tx.send(Response::HelloAck {
                    version: cfg.version.clone(),
                    did: ctx.our_did.clone(),
                });
            }
            Request::Ping => {
                let _ = tx.send(Response::Pong);
            }
            Request::Stop => {
                let _ = tx.send(Response::Stopping);
                stop.notify_one();
                break;
            }
            Request::Reset => {
                init_session_env();
                info!("session environment reset");
                let _ = tx.send(Response::ResetDone);
            }
            Request::DumpEnv => {
                let source = dump_env_source(&get_env());
                let _ = tx.send(Response::EnvDump { source });
            }
            Request::Status => {
                let endpoint_id = ctx.endpoint.lock().await.id();
                let did = ctx.our_did.clone();
                let ipns = did
                    .strip_prefix("did:ma:")
                    .map_or_else(|| did.clone(), |id| format!("/ipns/{id}"));
                let status = StatusInfo {
                    did,
                    ipns,
                    endpoint_id,
                    uptime_secs: unix_now().saturating_sub(started_at),
                    started_at,
                    ipfs_publisher: false,
                    ipfs_requests: 0,
                    version: cfg.version.clone(),
                };
                let _ = tx.send(Response::Status(status));
            }
            Request::Eval {
                id,
                source,
                isolated,
            } => {
                let outcome = eval_request(EvalJob {
                    ctx: &ctx,
                    eval_lock: &eval_lock,
                    tx: &tx,
                    id,
                    source: &source,
                    isolated,
                    isolated_env: &mut isolated_env,
                })
                .await;
                let _ = tx.send(Response::EvalResult { id, outcome });
            }
        }
    }

    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

/// One client's evaluation request, bundled so the evaluator entry point does
/// not grow an argument list per new piece of request state.
struct EvalJob<'a> {
    ctx: &'a Rc<HostCtx>,
    eval_lock: &'a tokio::sync::Mutex<()>,
    tx: &'a UnboundedSender<Response>,
    id: u64,
    source: &'a str,
    isolated: bool,
    isolated_env: &'a mut Option<Env>,
}

async fn eval_request(job: EvalJob<'_>) -> Result<Option<String>, String> {
    let EvalJob {
        ctx,
        eval_lock,
        tx,
        id,
        source,
        isolated,
        isolated_env,
    } = job;

    // Serialise evaluations across all connections.
    let _guard = eval_lock.lock().await;

    // Route (display …) output to this client for the duration of the eval.
    let display_tx = tx.clone();
    ctx.set_display_sink(Some(Box::new(move |text: &str| {
        let _ = display_tx.send(Response::Display {
            id,
            text: text.to_string(),
        });
    })));

    let scheme_ctx: Ctx = ctx.clone();
    let result = if is_dot_command_line(source) {
        // Dot commands act on host config, not the Scheme environment.
        eval_dot_line(source, &scheme_ctx)
    } else if isolated {
        let env = isolated_env.get_or_insert_with(Env::new_root).clone();
        eval_source_in(source, env, scheme_ctx).await
    } else {
        eval_source(source, scheme_ctx).await
    };

    ctx.set_display_sink(None);

    match result {
        Ok(SchemeVal::Nil) => Ok(None),
        Ok(val) => Ok(Some(val.display())),
        Err(e) => Err(format_scheme_err(&e)),
    }
}

/// Format a `SchemeErr` the same way the standalone REPL does.
#[must_use]
pub fn format_scheme_err(e: &SchemeErr) -> String {
    match e {
        SchemeErr::Runtime(msg) => format!("error: {msg}"),
        SchemeErr::MaError(msg) => format!("ma error: {msg}"),
        SchemeErr::Undefined(sym) => format!("undefined: {sym}"),
        SchemeErr::Arity {
            name,
            expected,
            got,
        } => format!("{name}: expected {expected} args, got {got}"),
        SchemeErr::ParseError(msg) => format!("parse error: {msg}"),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
