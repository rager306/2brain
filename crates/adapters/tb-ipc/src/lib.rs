//! Driving/Driven adapter: Unix-socket IPC daemon server and client with big-endian `u32`
//! length-prefixed JSON framing (max 16 MiB) compatible with the Black-Box TCK and G4 wire tests.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{CWD, Mode, OFlags, openat};
use rustix::io::Errno;
use serde_json::{Map, Value, json};
use tb_app::{AppDispatcher, AppError, IdempotentOutcome};
use tb_contracts::Locator;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio_util::sync::CancellationToken;

/// Maximum wire frame size (16 MiB).
pub const MAX_WIRE_FRAME: usize = 16 * 1024 * 1024;
/// Wire protocol version required for transparent read-only CLI-over-IPC fast paths.
pub const CLI_IPC_PROTOCOL_VERSION: u32 = tb_app::CLI_IPC_PROTOCOL_VERSION;
/// Maximum simultaneous Unix-socket IPC client connections accepted by the daemon.
pub const MAX_CONCURRENT_IPC_CONNECTIONS: usize = 128;
const IPC_EVENT_BUFFER: usize = 512;
const MAX_EVENT_SUBSCRIBERS: usize = 64;
const EVENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_INITIAL_BACKOFF: Duration = Duration::from_millis(200);
const BRIDGE_MAX_BACKOFF: Duration = Duration::from_secs(5);
const BRIDGE_UNSUPPORTED_BACKOFF: Duration = Duration::from_secs(30);
const SLOW_IPC_LOG_MS: u64 = 250;
const MAX_IPC_LOG_DETAIL_CHARS: usize = 256;
const TRACE_ENVELOPE_KEY: &str = "_trace";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct IpcTraceMeta {
    trace_id: Option<String>,
    principal: Option<String>,
}

fn extract_trace_meta(obj: &Map<String, Value>) -> IpcTraceMeta {
    let Some(meta) = obj.get(TRACE_ENVELOPE_KEY).and_then(Value::as_object) else {
        return IpcTraceMeta::default();
    };
    IpcTraceMeta {
        trace_id: meta
            .get("trace_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        principal: meta
            .get("principal")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    }
}

fn strip_trace_meta(obj: &Map<String, Value>) -> Cow<'_, Map<String, Value>> {
    if !obj.contains_key(TRACE_ENVELOPE_KEY) {
        return Cow::Borrowed(obj);
    }
    let mut cleaned = obj.clone();
    cleaned.remove(TRACE_ENVELOPE_KEY);
    Cow::Owned(cleaned)
}

struct IpcLogRecord<'a> {
    verb: &'a str,
    trace: &'a IpcTraceMeta,
    outcome: &'a str,
    elapsed_ms: u64,
    detail: Option<&'a str>,
}

fn format_ipc_wide_event(rec: &IpcLogRecord<'_>) -> String {
    let ts_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut obj = Map::new();
    obj.insert("schema".into(), json!("2brain.log/v1"));
    obj.insert("ts_unix".into(), json!(ts_unix));
    obj.insert("component".into(), json!("ipc"));
    obj.insert("event".into(), json!("ipc.dispatch"));
    obj.insert("verb".into(), json!(rec.verb));
    obj.insert("outcome".into(), json!(rec.outcome));
    obj.insert("elapsed_ms".into(), json!(rec.elapsed_ms));
    if let Some(ref tid) = rec.trace.trace_id {
        obj.insert("trace_id".into(), json!(tid));
    }
    if let Some(ref principal) = rec.trace.principal {
        obj.insert("principal".into(), json!(principal));
    }
    if let Some(msg) = rec.detail {
        let bounded: String = if msg.chars().count() > MAX_IPC_LOG_DETAIL_CHARS {
            let mut s: String = msg.chars().take(MAX_IPC_LOG_DETAIL_CHARS).collect();
            s.push_str("...");
            s
        } else {
            msg.to_owned()
        };
        obj.insert("detail".into(), json!(bounded));
    }
    Value::Object(obj).to_string()
}

fn jittered_backoff(base: Duration) -> Duration {
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let max_jitter = (base_ms / 4).max(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    base.saturating_add(Duration::from_millis(nanos % max_jitter))
}

/// Broadcast hub for workspace note change events streamed from `2brain daemon`
/// to connected Unix-socket clients (`{"subscribe": "resources"}`).
#[derive(Clone, Debug)]
pub struct IpcEventHub {
    tx: broadcast::Sender<Locator>,
}

impl Default for IpcEventHub {
    fn default() -> Self {
        Self::new()
    }
}

impl IpcEventHub {
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(IPC_EVENT_BUFFER);
        Self { tx }
    }

    /// Publish a single changed workspace [`Locator`].
    pub fn publish_locator(&self, locator: Locator) {
        let _ = self.tx.send(locator);
    }

    /// Publish a batch of changed workspace [`Locator`]s.
    pub fn publish_locators(&self, locators: &[Locator]) {
        for loc in locators {
            let _ = self.tx.send(loc.clone());
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Locator> {
        self.tx.subscribe()
    }
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC protocol error: {0}")]
    Protocol(String),
    #[error("daemon already running for socket: {0}")]
    AlreadyRunning(PathBuf),
}

/// Resolve the 2brain home directory (`$2BRAIN_HOME` or `$HOME/.2brain`).
#[must_use]
pub fn two_brain_home_dir() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("2BRAIN_HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home).join(".2brain"));
    }
    None
}

/// Resolve the runtime socket directory (`$2BRAIN_HOME/engine/run` or `$HOME/.2brain/engine/run`).
#[must_use]
pub fn run_dir() -> PathBuf {
    two_brain_home_dir()
        .map(|h| h.join("engine").join("run"))
        .unwrap_or_else(|| PathBuf::from("/tmp/.2brain/engine/run"))
}

/// Deterministic Unix socket path for `canonical_workspace_root` (64-bit FNV-1a hex,
/// matching existing client/daemon socket conventions).
#[must_use]
pub fn socket_path_for(canonical_workspace_root: &Path) -> PathBuf {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in canonical_workspace_root.to_string_lossy().as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    run_dir().join(format!("{hash:016x}.sock"))
}

/// Exclusive daemon ownership lock preventing a second daemon from hijacking a live socket.
pub struct DaemonLock {
    _file: fs::File,
}

impl DaemonLock {
    pub fn try_acquire(socket_path: &Path) -> Result<Self, IpcError> {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let lock_path = socket_path.with_extension("lock");
        // Zero-TOCTOU atomic open refusing both live and dangling symlinks via O_NOFOLLOW (Rule #6/#8/#19).
        let owned_fd = match openat(
            CWD,
            &lock_path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => fd,
            Err(Errno::LOOP) => {
                return Err(IpcError::Protocol(format!(
                    "refusing symlink daemon lock: {}",
                    lock_path.display()
                )));
            }
            Err(err) => return Err(IpcError::Io(std::io::Error::from(err))),
        };
        let file = fs::File::from(owned_fd);
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(IpcError::Protocol(format!(
                "refusing non-regular daemon lock: {}",
                lock_path.display()
            )));
        }
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(IpcError::AlreadyRunning(socket_path.to_path_buf()))
            }
            Err(std::fs::TryLockError::Error(err)) => Err(IpcError::Io(err)),
        }
    }
}

/// Events emitted by the daemon push resource-update stream bridge.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResourceBridgeEvent {
    /// A workspace note changed on the daemon.
    Updated(Locator),
    /// The daemon broadcast channel dropped `skipped` events under load.
    Lagged(u64),
}

#[derive(Clone)]
struct SocketServerCtx {
    dispatcher: Arc<dyn AppDispatcher>,
    events: Option<IpcEventHub>,
    watch_rx: Option<watch::Receiver<u64>>,
    sub_slots: Arc<Semaphore>,
    shutdown: CancellationToken,
}

impl SocketServerCtx {
    fn new(
        dispatcher: Arc<dyn AppDispatcher>,
        events: Option<IpcEventHub>,
        watch_rx: Option<watch::Receiver<u64>>,
        max_event_subscribers: usize,
    ) -> (Self, tokio_util::sync::DropGuard) {
        let shutdown = CancellationToken::new();
        let guard = shutdown.clone().drop_guard();
        (
            Self {
                dispatcher,
                events,
                watch_rx,
                sub_slots: Arc::new(Semaphore::new(max_event_subscribers)),
                shutdown,
            },
            guard,
        )
    }
}

/// Serve big-endian `u32` framed requests over a Unix domain socket until cancelled/shutdown.
pub async fn serve_unix_socket(
    socket_path: &Path,
    dispatcher: Arc<dyn AppDispatcher>,
) -> Result<(), IpcError> {
    serve_unix_socket_with_events(socket_path, dispatcher, None).await
}

/// Serve big-endian `u32` framed requests and optional push resource update streams
/// (`{"subscribe": "resources"}`) over a Unix domain socket until cancelled/shutdown.
pub async fn serve_unix_socket_with_events(
    socket_path: &Path,
    dispatcher: Arc<dyn AppDispatcher>,
    events: Option<IpcEventHub>,
) -> Result<(), IpcError> {
    serve_unix_socket_with_events_and_watch(socket_path, dispatcher, events, None).await
}

/// Serve big-endian `u32` framed requests, optional push resource update streams, and an
/// async `tokio::sync::watch::Receiver<u64>` generation channel so `tb_watch` long-polls
/// execute asynchronously without consuming `spawn_blocking` threads.
pub async fn serve_unix_socket_with_events_and_watch(
    socket_path: &Path,
    dispatcher: Arc<dyn AppDispatcher>,
    events: Option<IpcEventHub>,
    watch_rx: Option<watch::Receiver<u64>>,
) -> Result<(), IpcError> {
    let (ctx, _shutdown_guard) =
        SocketServerCtx::new(dispatcher, events, watch_rx, MAX_EVENT_SUBSCRIBERS);
    serve_unix_socket_inner(socket_path, ctx, MAX_CONCURRENT_IPC_CONNECTIONS).await
}

async fn serve_unix_socket_inner(
    socket_path: &Path,
    ctx: SocketServerCtx,
    max_connections: usize,
) -> Result<(), IpcError> {
    let _daemon_lock = DaemonLock::try_acquire(socket_path)?;
    if fs::symlink_metadata(socket_path).is_ok() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)?;
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    let conn_slots = Arc::new(Semaphore::new(max_connections.max(1)));
    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(conn_permit) = Arc::clone(&conn_slots).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let conn_ctx = ctx.clone();
        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            let _ = handle_connection(stream, conn_ctx).await;
        });
    }
}

async fn handle_subscribe_request(
    mut stream: UnixStream,
    obj: &Map<String, Value>,
    stream_kind: &str,
    ctx: &SocketServerCtx,
) -> Result<(), IpcError> {
    let id = obj.get("id").cloned().unwrap_or_else(|| json!(1));
    let err_msg = if stream_kind != "resources" {
        Some(format!("unsupported subscribe stream '{stream_kind}'"))
    } else if ctx.events.is_none() {
        Some("resource event stream unavailable".to_owned())
    } else {
        None
    };
    if let Some(msg) = err_msg {
        let reply = json!({ "type": "error", "id": id, "error": msg });
        let _ =
            tokio::time::timeout(EVENT_WRITE_TIMEOUT, write_async_frame(&mut stream, &reply)).await;
        return Ok(());
    }
    let Ok(permit) = Arc::clone(&ctx.sub_slots).try_acquire_owned() else {
        let reply = json!({
            "type": "error",
            "id": id,
            "error": "policy/subscription_quota: too many active IPC resource subscribers",
        });
        let _ =
            tokio::time::timeout(EVENT_WRITE_TIMEOUT, write_async_frame(&mut stream, &reply)).await;
        return Ok(());
    };
    let rx = ctx.events.as_ref().expect("checked above").subscribe();
    let ack = json!({ "type": "subscribed", "id": id, "stream": "resources" });
    tokio::time::timeout(EVENT_WRITE_TIMEOUT, write_async_frame(&mut stream, &ack))
        .await
        .map_err(|_| IpcError::Protocol("timed out writing subscribe ack".into()))??;
    stream_resource_events_to_client(stream, rx, permit, ctx.shutdown.clone()).await
}

async fn handle_async_watch_request(
    stream: &mut UnixStream,
    obj: &Map<String, Value>,
    base_rx: &watch::Receiver<u64>,
    shutdown: &CancellationToken,
) -> Result<bool, IpcError> {
    let id = obj.get("id").cloned().unwrap_or_else(|| json!(1));
    let mut rx = base_rx.clone();
    let target = obj
        .get("since_generation")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| *rx.borrow_and_update());
    let timeout_ms = obj
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(5_000)
        .clamp(10, 30_000);
    let wait_fut = async {
        while *rx.borrow_and_update() <= target {
            if rx.changed().await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        () = shutdown.cancelled() => return Ok(false),
        _ = tokio::time::timeout(Duration::from_millis(timeout_ms), wait_fut) => {}
    }
    let current = *rx.borrow();
    let reply = json!({
        "type": "response",
        "id": id,
        "ready": true,
        "result": {
            "watch": {
                "changed": current > target,
                "since_generation": target,
                "generation": current,
            }
        }
    });
    write_async_frame(stream, &reply).await?;
    Ok(true)
}

async fn dispatch_blocking_request(ctx: &SocketServerCtx, req: Value) -> Value {
    let req_id = req
        .as_object()
        .and_then(|o| o.get("id"))
        .cloned()
        .unwrap_or_else(|| json!(1));
    let req_cancel = CancellationToken::new();
    let _req_cancel_guard = req_cancel.clone().drop_guard();
    let cancel_worker = req_cancel.clone();
    let shutdown_worker = ctx.shutdown.clone();
    let disp = Arc::clone(&ctx.dispatcher);
    tokio::task::spawn_blocking(move || {
        if cancel_worker.is_cancelled() || shutdown_worker.is_cancelled() {
            return json!({
                "type": "error",
                "id": req_id,
                "error": "cancelled: IPC request cancelled before execution",
            });
        }
        dispatch_wire_frame(disp.as_ref(), &req)
    })
    .await
    .unwrap_or_else(|e| {
        json!({
            "type": "error",
            "id": 0,
            "error": format!("worker task panicked: {e}"),
        })
    })
}

async fn handle_connection(mut stream: UnixStream, ctx: SocketServerCtx) -> Result<(), IpcError> {
    loop {
        let body = tokio::select! {
            () = ctx.shutdown.cancelled() => return Ok(()),
            res = read_async_frame(&mut stream) => match res? {
                Some(b) => b,
                None => return Ok(()),
            }
        };

        let req: Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(err) => {
                let reply = json!({
                    "type": "error",
                    "id": 0,
                    "error": format!("malformed JSON request: {err}"),
                });
                write_async_frame(&mut stream, &reply).await?;
                continue;
            }
        };

        if let Some(obj) = req.as_object() {
            if obj.get("read").is_none()
                && obj.get("mutation").is_none()
                && let Some(stream_kind) = obj.get("subscribe").and_then(Value::as_str)
            {
                return handle_subscribe_request(stream, obj, stream_kind, &ctx).await;
            }
            if obj.get("read").and_then(Value::as_str) == Some("watch")
                && let Some(ref base_rx) = ctx.watch_rx
            {
                if !handle_async_watch_request(&mut stream, obj, base_rx, &ctx.shutdown).await? {
                    return Ok(());
                }
                continue;
            }
        }

        let reply = dispatch_blocking_request(&ctx, req).await;
        write_async_frame(&mut stream, &reply).await?;
    }
}

async fn read_async_frame(stream: &mut UnixStream) -> Result<Option<Vec<u8>>, IpcError> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(IpcError::Io(err)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_WIRE_FRAME {
        return Err(IpcError::Protocol(format!(
            "invalid wire frame length {len}"
        )));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    Ok(Some(body))
}

async fn stream_resource_events_to_client(
    mut stream: UnixStream,
    mut rx: broadcast::Receiver<Locator>,
    _permit: OwnedSemaphorePermit,
    shutdown: CancellationToken,
) -> Result<(), IpcError> {
    let mut probe_buf = [0u8; 16];
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return Ok(()),
            recv = rx.recv() => match recv {
                Ok(loc) => {
                    let frame = json!({
                        "type": "event",
                        "stream": "resources",
                        "repo": loc.repo,
                        "path": loc.path,
                    });
                    match tokio::time::timeout(
                        EVENT_WRITE_TIMEOUT,
                        write_async_frame(&mut stream, &frame),
                    ).await {
                        Ok(Ok(())) => {}
                        _ => return Ok(()),
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    let frame = json!({
                        "type": "event",
                        "stream": "resources",
                        "lagged": skipped,
                    });
                    match tokio::time::timeout(
                        EVENT_WRITE_TIMEOUT,
                        write_async_frame(&mut stream, &frame),
                    ).await {
                        Ok(Ok(())) => {}
                        _ => return Ok(()),
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            // Detect peer disconnect (or unexpected inbound bytes on a push-only socket) immediately.
            read_res = stream.read(&mut probe_buf) => match read_res {
                Ok(0) | Err(_) => return Ok(()),
                Ok(_) => return Ok(()),
            }
        }
    }
}

/// Connect and perform the `{"subscribe": "resources"}` handshake against a daemon Unix socket.
/// Returns the subscribed [`UnixStream`] on success, or an [`IpcError`] if the daemon is
/// unreachable, older/unsupported, or at subscriber quota.
pub async fn connect_resource_event_stream(socket_path: &Path) -> Result<UnixStream, IpcError> {
    let mut stream =
        tokio::time::timeout(BRIDGE_HANDSHAKE_TIMEOUT, UnixStream::connect(socket_path))
            .await
            .map_err(|_| {
                IpcError::Protocol("timed out connecting to daemon event stream".into())
            })??;
    let sub_req = json!({ "subscribe": "resources", "id": 1 });
    let raw_ack = tokio::time::timeout(BRIDGE_HANDSHAKE_TIMEOUT, async {
        write_async_frame(&mut stream, &sub_req).await?;
        read_async_frame(&mut stream).await
    })
    .await
    .map_err(|_| IpcError::Protocol("timed out waiting for subscribe ack".into()))??
    .ok_or_else(|| IpcError::Protocol("daemon closed connection before subscribe ack".into()))?;

    let val: Value = serde_json::from_slice(&raw_ack)
        .map_err(|e| IpcError::Protocol(format!("malformed subscribe ack JSON: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Err(IpcError::Protocol(
            "subscribe ack must be a JSON object".into(),
        ));
    };
    if obj.get("type").and_then(Value::as_str) == Some("subscribed")
        && obj.get("stream").and_then(Value::as_str) == Some("resources")
    {
        return Ok(stream);
    }
    let err_msg = obj
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("daemon rejected resource subscription");
    Err(IpcError::Protocol(err_msg.to_owned()))
}

/// Connect to a `2brain daemon` Unix socket, subscribe to its `resources` push stream,
/// validate every inbound [`Locator`] fail-closed, and invoke `on_locator`.
/// Reconnects with bounded exponential backoff across daemon restarts until `cancel` triggers.
pub fn spawn_resource_event_bridge<F>(
    socket_path: PathBuf,
    cancel: CancellationToken,
    on_locator: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(Locator) + Send + Sync + 'static,
{
    spawn_resource_event_bridge_with_initial(socket_path, None, cancel, on_locator)
}

/// Same as [`spawn_resource_event_bridge`], starting from an already-handshaked [`UnixStream`]
/// returned by [`connect_resource_event_stream`] so capability checks do not consume a second slot.
pub fn spawn_resource_event_bridge_with_initial<F>(
    socket_path: PathBuf,
    initial_stream: Option<UnixStream>,
    cancel: CancellationToken,
    on_locator: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(Locator) + Send + Sync + 'static,
{
    spawn_resource_event_bridge_events(socket_path, initial_stream, cancel, move |ev| {
        if let ResourceBridgeEvent::Updated(loc) = ev {
            on_locator(loc);
        }
    })
}

fn decode_bridge_event(bytes: &[u8]) -> Option<ResourceBridgeEvent> {
    let val = serde_json::from_slice::<Value>(bytes).ok()?;
    let obj = val.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("event")
        || obj.get("stream").and_then(Value::as_str) != Some("resources")
    {
        return None;
    }
    if let Some(skipped) = obj.get("lagged").and_then(Value::as_u64) {
        return Some(ResourceBridgeEvent::Lagged(skipped));
    }
    let repo = obj.get("repo").and_then(Value::as_str)?;
    let path = obj.get("path").and_then(Value::as_str)?;
    Locator::new(repo, path)
        .ok()
        .map(ResourceBridgeEvent::Updated)
}

async fn connect_bridge_stream(
    socket_path: &Path,
    initial_stream: &mut Option<UnixStream>,
    cancel: &CancellationToken,
    backoff: &mut Duration,
) -> Option<UnixStream> {
    loop {
        if cancel.is_cancelled() {
            return None;
        }
        if let Some(stream) = initial_stream.take() {
            *backoff = BRIDGE_INITIAL_BACKOFF;
            return Some(stream);
        }
        let res = tokio::select! {
            () = cancel.cancelled() => return None,
            r = connect_resource_event_stream(socket_path) => r,
        };
        match res {
            Ok(stream) => {
                *backoff = BRIDGE_INITIAL_BACKOFF;
                return Some(stream);
            }
            Err(IpcError::Protocol(_)) => {
                if sleep_or_cancel(cancel, BRIDGE_UNSUPPORTED_BACKOFF).await {
                    return None;
                }
            }
            Err(_) => {
                if sleep_or_cancel(cancel, jittered_backoff(*backoff)).await {
                    return None;
                }
                *backoff = (*backoff * 2).min(BRIDGE_MAX_BACKOFF);
            }
        }
    }
}

/// Same as [`spawn_resource_event_bridge_with_initial`], delivering both note updates
/// (`ResourceBridgeEvent::Updated`) and dropped-event lag frames (`ResourceBridgeEvent::Lagged`).
pub fn spawn_resource_event_bridge_events<F>(
    socket_path: PathBuf,
    mut initial_stream: Option<UnixStream>,
    cancel: CancellationToken,
    on_event: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(ResourceBridgeEvent) + Send + Sync + 'static,
{
    tokio::spawn(async move {
        let mut backoff = BRIDGE_INITIAL_BACKOFF;
        while let Some(mut stream) =
            connect_bridge_stream(&socket_path, &mut initial_stream, &cancel, &mut backoff).await
        {
            loop {
                let next_frame = tokio::select! {
                    () = cancel.cancelled() => return,
                    res = read_async_frame(&mut stream) => res,
                };
                match next_frame {
                    Ok(Some(bytes)) => match decode_bridge_event(&bytes) {
                        Some(ev) => on_event(ev),
                        None => break,
                    },
                    Ok(None) | Err(_) => break,
                }
            }
            if sleep_or_cancel(&cancel, jittered_backoff(backoff)).await {
                break;
            }
            backoff = (backoff * 2).min(BRIDGE_MAX_BACKOFF);
        }
    })
}

async fn sleep_or_cancel(cancel: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        () = cancel.cancelled() => true,
        () = tokio::time::sleep(duration) => false,
    }
}

async fn write_async_frame(stream: &mut UnixStream, value: &Value) -> Result<(), IpcError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| IpcError::Protocol(format!("failed to serialize response: {e}")))?;
    if bytes.len() > MAX_WIRE_FRAME {
        return Err(IpcError::Protocol(format!(
            "wire response exceeds max frame size: {}",
            bytes.len()
        )));
    }
    let len_u32 = u32::try_from(bytes.len()).map_err(|_| {
        IpcError::Protocol(format!(
            "wire response exceeds max frame size: {}",
            bytes.len()
        ))
    })?;
    let header = len_u32.to_be_bytes();
    stream.write_all(&header).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

fn classify_ipc_outcome(is_err: bool, is_mutation: bool, elapsed_ms: u64) -> Option<&'static str> {
    if is_err {
        Some("error")
    } else if elapsed_ms >= SLOW_IPC_LOG_MS {
        Some("slow")
    } else if is_mutation {
        Some("ok")
    } else {
        None
    }
}

fn maybe_log_ipc_dispatch(
    verb: &str,
    trace: &IpcTraceMeta,
    reply: &Value,
    (elapsed_ms, is_mutation): (u64, bool),
) {
    let is_err = reply.get("type").and_then(Value::as_str) == Some("error");
    let Some(outcome) = classify_ipc_outcome(is_err, is_mutation, elapsed_ms) else {
        return;
    };
    let detail = is_err
        .then(|| reply.get("error").and_then(Value::as_str))
        .flatten();
    eprintln!(
        "{}",
        format_ipc_wide_event(&IpcLogRecord {
            verb,
            trace,
            outcome,
            elapsed_ms,
            detail,
        })
    );
}

fn elapsed_ms_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn dispatch_wire_frame(dispatcher: &dyn AppDispatcher, req: &Value) -> Value {
    let started = Instant::now();
    let Some(obj) = req.as_object() else {
        return json!({ "type": "error", "id": 0, "error": "request must be a JSON object" });
    };
    let id = obj.get("id").cloned().unwrap_or_else(|| json!(1));
    let trace = extract_trace_meta(obj);
    let clean_args = strip_trace_meta(obj);

    if let Some(read_verb) = obj.get("read").and_then(Value::as_str) {
        let reply = match dispatcher.call_read(read_verb, clean_args.as_ref()) {
            Ok(result) => json!({
                "type": "response",
                "id": id,
                "ready": true,
                "result": result,
            }),
            Err(err) => error_frame(&id, &err),
        };
        maybe_log_ipc_dispatch(
            read_verb,
            &trace,
            &reply,
            (elapsed_ms_since(started), false),
        );
        return reply;
    }

    if let Some(mut_verb) = obj.get("mutation").and_then(Value::as_str) {
        let reply = match dispatcher.call_mutation(mut_verb, clean_args.as_ref()) {
            Ok(outcome) => {
                let mut frame = Map::new();
                frame.insert("type".into(), json!("response"));
                frame.insert("id".into(), id);
                frame.insert("ready".into(), json!(true));
                frame.insert("result".into(), outcome.payload);
                if let Some(state) = outcome.outcome_state {
                    frame.insert("outcome_state".into(), json!(state));
                }
                if outcome.replayed {
                    frame.insert("replayed".into(), json!(true));
                }
                Value::Object(frame)
            }
            Err(err) => error_frame(&id, &err),
        };
        maybe_log_ipc_dispatch(mut_verb, &trace, &reply, (elapsed_ms_since(started), true));
        return reply;
    }

    let reply = json!({
        "type": "error",
        "id": id,
        "error": "wire frame must specify either 'read' or 'mutation'",
    });
    maybe_log_ipc_dispatch(
        "unknown",
        &trace,
        &reply,
        (elapsed_ms_since(started), false),
    );
    reply
}

fn error_frame(id: &Value, err: &AppError) -> Value {
    let mut frame = Map::new();
    frame.insert("type".into(), json!("error"));
    frame.insert("id".into(), id.clone());
    frame.insert("error".into(), json!(err.to_string()));
    if let Some(state) = err.outcome_state() {
        frame.insert("outcome_state".into(), json!(state));
    }
    Value::Object(frame)
}

/// Blocking Unix-socket IPC client implementing [`AppDispatcher`] for thin `2brain mcp <socket>`.
#[derive(Clone, Debug)]
pub struct IpcClient {
    socket_path: PathBuf,
    timeout: Duration,
    principal: Option<String>,
    trace_seq: Arc<AtomicU64>,
}

impl IpcClient {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self::with_timeout(socket_path, Duration::from_secs(60))
    }

    #[must_use]
    pub fn with_timeout(socket_path: PathBuf, timeout: Duration) -> Self {
        Self {
            socket_path,
            timeout,
            principal: None,
            trace_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Attach a caller `principal` forwarded inside the internal `_trace` envelope for daemon logs.
    #[must_use]
    pub fn with_principal(mut self, principal: impl Into<String>) -> Self {
        self.principal = Some(principal.into());
        self
    }

    /// Conditionally attach an optional caller `principal` for daemon IPC logs.
    #[must_use]
    pub fn with_optional_principal(mut self, principal: Option<&str>) -> Self {
        self.principal = principal.map(ToOwned::to_owned);
        self
    }

    fn build_request_frame(&self, kind: &str, verb: &str, args: &Map<String, Value>) -> Value {
        let mut req = args.clone();
        req.insert(kind.into(), json!(verb));
        req.insert("id".into(), json!(1));
        let trace_id = tb_app::trace_ctx::current_trace_id().unwrap_or_else(|| {
            let seq = self.trace_seq.fetch_add(1, Ordering::Relaxed);
            format!("ipc-{}-{seq}", std::process::id())
        });
        let mut trace = Map::new();
        trace.insert("trace_id".into(), json!(trace_id));
        if let Some(ref p) = self.principal {
            trace.insert("principal".into(), json!(p));
        }
        req.insert(TRACE_ENVELOPE_KEY.into(), Value::Object(trace));
        Value::Object(req)
    }

    fn exchange(&self, frame: &Value) -> Result<Value, AppError> {
        let body = serde_json::to_vec(frame)
            .map_err(|e| AppError::Io(format!("serialize IPC request: {e}")))?;
        if body.len() > MAX_WIRE_FRAME {
            return Err(AppError::InvalidArguments(
                "IPC request exceeds 16 MiB".into(),
            ));
        }
        let mut stream = StdUnixStream::connect(&self.socket_path).map_err(|e| {
            AppError::Io(format!(
                "failed to connect to daemon socket '{}': {e}",
                self.socket_path.display()
            ))
        })?;
        let _ = stream.set_read_timeout(Some(self.timeout));
        let _ = stream.set_write_timeout(Some(self.timeout));

        let len_u32 = u32::try_from(body.len())
            .map_err(|_| AppError::InvalidArguments("IPC request exceeds 16 MiB".into()))?;
        let header = len_u32.to_be_bytes();
        stream
            .write_all(&header)
            .and_then(|()| stream.write_all(&body))
            .and_then(|()| stream.flush())
            .map_err(|e| AppError::Io(format!("IPC write failed: {e}")))?;

        let mut resp_header = [0u8; 4];
        stream
            .read_exact(&mut resp_header)
            .map_err(|e| AppError::Io(format!("IPC read header failed: {e}")))?;
        let resp_len = u32::from_be_bytes(resp_header) as usize;
        if resp_len == 0 || resp_len > MAX_WIRE_FRAME {
            return Err(AppError::Io(format!(
                "invalid IPC response length {resp_len}"
            )));
        }
        let mut resp_body = vec![0u8; resp_len];
        stream
            .read_exact(&mut resp_body)
            .map_err(|e| AppError::Io(format!("IPC read body failed: {e}")))?;
        serde_json::from_slice(&resp_body)
            .map_err(|e| AppError::Io(format!("malformed IPC response JSON: {e}")))
    }
}

impl AppDispatcher for IpcClient {
    fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
        let frame = self.build_request_frame("read", verb, args);
        let reply = self.exchange(&frame)?;
        if reply.get("type").and_then(Value::as_str) == Some("response") {
            return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
        }
        Err(decode_ipc_error(&reply))
    }

    fn call_mutation(
        &self,
        verb: &str,
        args: &Map<String, Value>,
    ) -> Result<IdempotentOutcome, AppError> {
        let frame = self.build_request_frame("mutation", verb, args);
        let reply = self.exchange(&frame)?;
        if reply.get("type").and_then(Value::as_str) == Some("response") {
            let outcome_state = match reply.get("outcome_state").and_then(Value::as_str) {
                Some("committed") => Some("committed"),
                Some("rejected") => Some("rejected"),
                Some("compensated") => Some("compensated"),
                Some("preview") => Some("preview"),
                Some("failed") => Some("failed"),
                Some("unknown") => Some("unknown"),
                _ => None,
            };
            let replayed = reply
                .get("replayed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return Ok(IdempotentOutcome {
                payload: reply.get("result").cloned().unwrap_or(Value::Null),
                outcome_state,
                replayed,
            });
        }
        Err(decode_ipc_error(&reply))
    }
}

fn decode_ipc_error(reply: &Value) -> AppError {
    let msg = reply
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("daemon error")
        .to_owned();
    match reply.get("outcome_state").and_then(Value::as_str) {
        Some("unknown") => AppError::OutcomeUnknown(msg),
        Some("quota") => AppError::OutcomeQuota(msg),
        Some("conflict") => AppError::OutcomeConflict(msg),
        _ => {
            if let Some(rest) = msg.strip_prefix("invalid_arguments: ") {
                AppError::InvalidArguments(rest.to_owned())
            } else if let Some(rest) = msg.strip_prefix("not found: ") {
                AppError::NotFound(rest.to_owned())
            } else if msg.starts_with("snapshot_stale:") {
                AppError::SnapshotStale
            } else if msg.contains("expected_hash_mismatch") {
                AppError::CasMismatch(msg)
            } else if msg.contains("symlink") {
                AppError::SymlinkEscape(msg)
            } else if msg.contains("invalid_utf8") {
                AppError::InvalidUtf8(msg)
            } else if msg.contains("invalid_arguments") {
                AppError::InvalidArguments(msg)
            } else {
                AppError::Io(msg)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_daemon_lock_fails_closed_without_hijacking_socket() {
        let dir = std::env::temp_dir().join(format!("tb-ipc-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("ws.sock");
        let first = DaemonLock::try_acquire(&sock).expect("first daemon acquires lock");
        let second = DaemonLock::try_acquire(&sock);
        assert!(matches!(second, Err(IpcError::AlreadyRunning(_))));
        drop(first);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn socket_path_uses_deterministic_16_hex_fnv1a64_name() {
        let p = socket_path_for(Path::new("/tmp/sample-vault"));
        let fname = p.file_name().and_then(|n| n.to_str()).unwrap();
        assert!(fname.ends_with(".sock"));
        let stem = fname.strip_suffix(".sock").unwrap();
        assert_eq!(stem.len(), 16);
        assert!(stem.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    struct DummyDispatcher;

    impl AppDispatcher for DummyDispatcher {
        fn call_read(&self, _verb: &str, _args: &Map<String, Value>) -> Result<Value, AppError> {
            Ok(json!({ "ok": true }))
        }

        fn call_mutation(
            &self,
            _verb: &str,
            _args: &Map<String, Value>,
        ) -> Result<IdempotentOutcome, AppError> {
            Ok(IdempotentOutcome {
                payload: json!({ "ok": true }),
                outcome_state: Some("committed"),
                replayed: false,
            })
        }
    }

    #[tokio::test]
    async fn ipc_resource_event_stream_delivers_locators_and_reconnects_after_restart() {
        let dir = std::env::temp_dir().join(format!("tb-ipc-events-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("events.sock");

        let hub1 = IpcEventHub::new();
        let disp: Arc<dyn AppDispatcher> = Arc::new(DummyDispatcher);
        let sock1 = sock.clone();
        let hub1_srv = hub1.clone();
        let disp1 = Arc::clone(&disp);
        let srv1 = tokio::spawn(async move {
            let _ = serve_unix_socket_with_events(&sock1, disp1, Some(hub1_srv)).await;
        });

        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let bridge = spawn_resource_event_bridge(sock.clone(), cancel.clone(), move |loc| {
            let _ = tx.send(loc);
        });

        // Give bridge a moment to complete handshake, then publish first locator.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let loc1 = Locator::new("vault", "notes/first.md").unwrap();
        hub1.publish_locator(loc1.clone());

        let got1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("first locator timeout")
            .expect("first locator received");
        assert_eq!(got1, loc1);

        // Simulate daemon restart on the exact same socket path.
        srv1.abort();
        let _ = srv1.await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let hub2 = IpcEventHub::new();
        let sock2 = sock.clone();
        let hub2_srv = hub2.clone();
        let srv2 = tokio::spawn(async move {
            let _ = serve_unix_socket_with_events(&sock2, disp, Some(hub2_srv)).await;
        });

        // Wait for bridge backoff reconnect and publish second locator.
        let loc2 = Locator::new("vault", "notes/second.md").unwrap();
        let mut got2 = None;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            hub2.publish_locator(loc2.clone());
            if let Ok(Some(loc)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await
            {
                got2 = Some(loc);
                break;
            }
        }
        assert_eq!(got2, Some(loc2));

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), bridge).await;
        srv2.abort();
        let _ = srv2.await;
        let _ = fs::remove_dir_all(&dir);
    }

    async fn wait_for_socket_file(sock: &Path) {
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn send_subscribe_and_read(sock: &Path, id: u64) -> (UnixStream, Value) {
        let mut s = UnixStream::connect(sock).await.unwrap();
        write_async_frame(&mut s, &json!({ "subscribe": "resources", "id": id }))
            .await
            .unwrap();
        let raw = read_async_frame(&mut s).await.unwrap().unwrap();
        (s, serde_json::from_slice(&raw).unwrap())
    }

    #[tokio::test]
    async fn ipc_subscribe_fails_closed_when_disabled_or_quota_exceeded() {
        let dir = std::env::temp_dir().join(format!("tb-ipc-quota-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let sock_off = dir.join("off.sock");
        let disp: Arc<dyn AppDispatcher> = Arc::new(DummyDispatcher);
        let (sock_off_c, disp_c) = (sock_off.clone(), Arc::clone(&disp));
        let srv_off = tokio::spawn(async move {
            let _ = serve_unix_socket(&sock_off_c, disp_c).await;
        });
        wait_for_socket_file(&sock_off).await;
        let (_s, val) = send_subscribe_and_read(&sock_off, 7).await;
        assert_eq!(val["type"], "error");
        assert!(val["error"].as_str().unwrap().contains("unavailable"));
        srv_off.abort();

        let sock_q = dir.join("quota.sock");
        let hub = IpcEventHub::new();
        let sock_q_c = sock_q.clone();
        let srv_q = tokio::spawn(async move {
            let (ctx, _guard) = SocketServerCtx::new(disp, Some(hub), None, 1);
            let _ = serve_unix_socket_inner(&sock_q_c, ctx, MAX_CONCURRENT_IPC_CONNECTIONS).await;
        });
        wait_for_socket_file(&sock_q).await;
        let (s1, ack1) = send_subscribe_and_read(&sock_q, 1).await;
        assert_eq!(ack1["type"], "subscribed");
        let (s2, rej2) = send_subscribe_and_read(&sock_q, 2).await;
        assert_eq!(rej2["type"], "error");
        assert!(
            rej2["error"]
                .as_str()
                .unwrap()
                .contains("subscription_quota")
        );

        drop((s1, s2));
        srv_q.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_frame_with_subscribe_argument_is_not_hijacked_and_repo_slash_rejected() {
        assert!(Locator::new("secret/sub", "a.md").is_err());
        assert!(Locator::new("..", "a.md").is_err());

        let dir = std::env::temp_dir().join(format!("tb-ipc-hijack-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("hijack.sock");
        let hub = IpcEventHub::new();
        let disp: Arc<dyn AppDispatcher> = Arc::new(DummyDispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve_unix_socket_with_events(&sock_c, disp, Some(hub)).await;
        });
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut s = UnixStream::connect(&sock).await.unwrap();
        write_async_frame(
            &mut s,
            &json!({ "read": "overview", "subscribe": "resources", "id": 42 }),
        )
        .await
        .unwrap();
        let reply: Value =
            serde_json::from_slice(&read_async_frame(&mut s).await.unwrap().unwrap()).unwrap();
        assert_eq!(reply["type"], "response");
        assert_eq!(reply["id"], 42);
        assert_eq!(reply["result"]["ok"], true);

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ipc_preserves_outcome_unknown_and_preview_failed_states() {
        struct OutcomeStateDispatcher;
        impl AppDispatcher for OutcomeStateDispatcher {
            fn call_read(
                &self,
                _verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<Value, AppError> {
                Ok(json!({}))
            }
            fn call_mutation(
                &self,
                verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<IdempotentOutcome, AppError> {
                match verb {
                    "ambiguous" => Err(AppError::OutcomeUnknown("partial step failure".into())),
                    "preview_op" => Ok(IdempotentOutcome {
                        payload: json!({ "preview": true }),
                        outcome_state: Some("preview"),
                        replayed: false,
                    }),
                    "failed_op" => Ok(IdempotentOutcome {
                        payload: json!({ "failed": true }),
                        outcome_state: Some("failed"),
                        replayed: false,
                    }),
                    _ => Err(AppError::OutcomeQuota("quota hit".into())),
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("tb-ipc-outcome-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("outcome.sock");
        let disp: Arc<dyn AppDispatcher> = Arc::new(OutcomeStateDispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve_unix_socket(&sock_c, disp).await;
        });
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let client = IpcClient::new(sock.clone());
        let empty = Map::new();
        let err = tokio::task::spawn_blocking({
            let c = client.clone();
            let a = empty.clone();
            move || c.call_mutation("ambiguous", &a)
        })
        .await
        .unwrap();
        assert!(
            matches!(err, Err(AppError::OutcomeUnknown(ref m)) if m.contains("partial step failure")),
            "expected OutcomeUnknown over IPC, got {err:?}"
        );

        let prev = tokio::task::spawn_blocking({
            let c = client.clone();
            let a = empty.clone();
            move || c.call_mutation("preview_op", &a)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(prev.outcome_state, Some("preview"));

        let fail_out = tokio::task::spawn_blocking({
            let c = client.clone();
            let a = empty.clone();
            move || c.call_mutation("failed_op", &a)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(fail_out.outcome_state, Some("failed"));

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ipc_preserves_unknown_outcome_state_in_mutation_response_and_task_next_step_read() {
        struct Wave24Dispatcher;
        impl AppDispatcher for Wave24Dispatcher {
            fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
                if verb == "task_next_step" {
                    return Ok(json!({
                        "schema_version": "2brain.investigation-step/v1",
                        "task_id": args["packet"]["task_id"],
                        "decision": "stop",
                        "stop_reason": { "reason": "no_permitted_route" }
                    }));
                }
                Ok(json!({}))
            }
            fn call_mutation(
                &self,
                verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<IdempotentOutcome, AppError> {
                if verb == "run_procedure" {
                    return Ok(IdempotentOutcome {
                        payload: json!({ "run_receipt": { "operation_outcome": "unknown" } }),
                        outcome_state: Some("unknown"),
                        replayed: false,
                    });
                }
                Err(AppError::Unsupported(verb.to_owned()))
            }
        }

        let dir = std::env::temp_dir().join(format!("tb-ipc-wave24-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("wave24.sock");
        let disp: Arc<dyn AppDispatcher> = Arc::new(Wave24Dispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve_unix_socket(&sock_c, disp).await;
        });
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let client = IpcClient::new(sock.clone());

        // 1. Mutation response carrying outcome_state: "unknown" must decode as Some("unknown"), not None.
        let mut_res = tokio::task::spawn_blocking({
            let c = client.clone();
            move || c.call_mutation("run_procedure", &Map::new())
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(mut_res.outcome_state, Some("unknown"));
        assert_eq!(
            mut_res.payload["run_receipt"]["operation_outcome"],
            "unknown"
        );

        // 2. `task_next_step` read verb roundtrips cleanly over Unix socket.
        let read_args = json!({
            "packet": { "task_id": "t-ipc-1" },
            "candidates": []
        });
        let read_res = tokio::task::spawn_blocking({
            let c = client.clone();
            let a = read_args.as_object().unwrap().clone();
            move || c.call_read("task_next_step", &a)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(read_res["task_id"], "t-ipc-1");
        assert_eq!(read_res["decision"], "stop");

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn t10_daemon_lock_atomic_nofollow_refuses_live_and_dangling_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!("tb-ipc-t10-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Live symlink at `<socket>.lock` is refused without modifying/truncating target.
        let live_target = dir.join("victim.txt");
        fs::write(&live_target, "preserve-me").unwrap();
        let live_sock = dir.join("live.sock");
        let live_lock = live_sock.with_extension("lock");
        symlink(&live_target, &live_lock).unwrap();
        let err = DaemonLock::try_acquire(&live_sock)
            .err()
            .expect("live symlink lock must fail");
        assert!(
            matches!(err, IpcError::Protocol(ref m) if m.contains("symlink")),
            "expected symlink Protocol error, got {err:?}"
        );
        assert_eq!(fs::read_to_string(&live_target).unwrap(), "preserve-me");

        // 2. Dangling symlink at `<socket>.lock` is refused without creating target file.
        let dangling_target = dir.join("must-not-be-created.txt");
        let dangling_sock = dir.join("dangling.sock");
        let dangling_lock = dangling_sock.with_extension("lock");
        symlink(&dangling_target, &dangling_lock).unwrap();
        let err2 = DaemonLock::try_acquire(&dangling_sock)
            .err()
            .expect("dangling symlink lock must fail");
        assert!(
            matches!(err2, IpcError::Protocol(ref m) if m.contains("symlink")),
            "expected symlink Protocol error for dangling link, got {err2:?}"
        );
        assert!(
            !dangling_target.exists(),
            "O_NOFOLLOW must not create dangling symlink target"
        );

        // 3. Normal regular lock file still succeeds and holds exclusive flock.
        let ok_sock = dir.join("ok.sock");
        let _guard = DaemonLock::try_acquire(&ok_sock).expect("regular lock must succeed");
        assert!(matches!(
            DaemonLock::try_acquire(&ok_sock),
            Err(IpcError::AlreadyRunning(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ipc_invalid_arguments_decodes_without_io_error_prefix() {
        struct InvalidArgDispatcher;
        impl AppDispatcher for InvalidArgDispatcher {
            fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
                if verb == "diagnostics"
                    && let Some(sev) = args.get("severity").and_then(Value::as_str)
                    && sev == "bogus"
                {
                    return Err(AppError::InvalidArguments(
                        "invalid severity 'bogus' (expected error|warning|drift|info)".into(),
                    ));
                }
                Ok(json!({ "ok": true }))
            }
            fn call_mutation(
                &self,
                _verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<IdempotentOutcome, AppError> {
                Err(AppError::InvalidArguments("'content' is required".into()))
            }
        }

        // Direct unit check on decode_ipc_error (exact `invalid_arguments: ` prefix beats loose
        // `contains("symlink" | "expected_hash_mismatch" | "invalid_utf8")` fallbacks).
        let decoded = decode_ipc_error(&json!({
            "type": "error",
            "id": 1,
            "error": "invalid_arguments: invalid severity 'bogus'",
        }));
        assert!(matches!(decoded, AppError::InvalidArguments(_)));
        let display = decoded.to_string();
        assert_eq!(display, "invalid_arguments: invalid severity 'bogus'");
        assert!(!display.contains("io_error"));

        for tricky in [
            "invalid_arguments: invalid severity 'symlink'",
            "invalid_arguments: invalid label 'expected_hash_mismatch'",
            "invalid_arguments: invalid token 'invalid_utf8'",
        ] {
            let err = decode_ipc_error(&json!({ "type": "error", "id": 1, "error": tricky }));
            assert!(
                matches!(err, AppError::InvalidArguments(_)),
                "exact invalid_arguments prefix must not be hijacked by substring matchers: {err:?}"
            );
            assert_eq!(err.to_string(), tricky);
        }

        // Live Unix-socket roundtrip check.
        let dir = std::env::temp_dir().join(format!("tb-ipc-invarg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("invarg.sock");
        let disp: Arc<dyn AppDispatcher> = Arc::new(InvalidArgDispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve_unix_socket(&sock_c, disp).await;
        });
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let client = IpcClient::new(sock.clone());
        let read_err = tokio::task::spawn_blocking({
            let c = client.clone();
            move || {
                let mut a = Map::new();
                a.insert("severity".into(), json!("bogus"));
                c.call_read("diagnostics", &a).unwrap_err()
            }
        })
        .await
        .unwrap();
        assert!(
            matches!(read_err, AppError::InvalidArguments(_)),
            "expected AppError::InvalidArguments, got {read_err:?}"
        );
        assert!(
            !read_err.to_string().contains("io_error"),
            "must not emit bogus io_error prefix: {read_err}"
        );

        let mut_err = tokio::task::spawn_blocking(move || {
            client
                .call_mutation("create_file", &Map::new())
                .unwrap_err()
        })
        .await
        .unwrap();
        assert!(matches!(mut_err, AppError::InvalidArguments(_)));
        assert!(!mut_err.to_string().contains("io_error"));

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn t3_ipc_roundtrip_preserves_post_write_diagnostics_and_target_not_found() {
        struct Wave36IpcDispatcher;
        impl AppDispatcher for Wave36IpcDispatcher {
            fn call_read(
                &self,
                _verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<Value, AppError> {
                Ok(json!({ "ok": true }))
            }
            fn call_mutation(
                &self,
                verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<IdempotentOutcome, AppError> {
                if verb == "edit_file" {
                    return Err(AppError::InvalidArguments(
                        "target text not found in current file".into(),
                    ));
                }
                Ok(IdempotentOutcome {
                    payload: json!({
                        "create_file": {
                            "repo": "primary",
                            "path": "a.md",
                            "sha256": "deadbeef",
                            "hash": "deadbeef",
                            "commit": "c1"
                        },
                        "post_write_diagnostics": [
                            {
                                "repo": "primary",
                                "path": "a.md",
                                "byte_start": 10,
                                "code": "unresolved-link",
                                "severity": "warning",
                                "message": "unresolved wikilink '[[missing]]'"
                            }
                        ],
                        "post_write_diagnostics_total": 1,
                        "post_write_diagnostics_truncated": false
                    }),
                    outcome_state: Some("committed"),
                    replayed: false,
                })
            }
        }

        let dir = std::env::temp_dir().join(format!("tb-ipc-w36-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("w36.sock");
        let disp: Arc<dyn AppDispatcher> = Arc::new(Wave36IpcDispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve_unix_socket(&sock_c, disp).await;
        });
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let client = IpcClient::new(sock.clone());
        let ok_res = tokio::task::spawn_blocking({
            let c = client.clone();
            move || c.call_mutation("create_file", &Map::new()).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(ok_res.payload["post_write_diagnostics_total"], 1);
        assert_eq!(ok_res.payload["post_write_diagnostics_truncated"], false);
        assert_eq!(
            ok_res.payload["post_write_diagnostics"][0]["code"],
            "unresolved-link"
        );

        let err = tokio::task::spawn_blocking(move || {
            client.call_mutation("edit_file", &Map::new()).unwrap_err()
        })
        .await
        .unwrap();
        assert!(matches!(err, AppError::InvalidArguments(_)));
        assert_eq!(
            err.to_string(),
            "invalid_arguments: target text not found in current file"
        );
        assert!(!err.to_string().contains("io_error"));

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn t2_ipc_context_roundtrip_preserves_as_of_and_cost_elapsed_ms() {
        struct Wave37ContextDispatcher;
        impl AppDispatcher for Wave37ContextDispatcher {
            fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
                if verb == "context" {
                    let as_of = args.get("as_of").and_then(Value::as_str);
                    if as_of == Some("not-a-date") {
                        return Err(AppError::InvalidArguments(
                            "invalid 'as_of' date 'not-a-date': expected ISO-8601 YYYY-MM-DD"
                                .into(),
                        ));
                    }
                    return Ok(json!({
                        "context": {
                            "query": args.get("query").and_then(Value::as_str).unwrap_or(""),
                            "as_of": as_of,
                            "not_modified": false,
                            "cost": { "elapsed_ms": 1.25 },
                            "fragments": []
                        }
                    }));
                }
                Ok(json!({}))
            }
            fn call_mutation(
                &self,
                verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<IdempotentOutcome, AppError> {
                Err(AppError::Unsupported(verb.to_owned()))
            }
        }

        let dir = std::env::temp_dir().join(format!("tb-ipc-w37-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("w37.sock");
        let disp: Arc<dyn AppDispatcher> = Arc::new(Wave37ContextDispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ = serve_unix_socket(&sock_c, disp).await;
        });
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let client = IpcClient::new(sock.clone());
        let args = json!({ "query": "tls", "as_of": "2026-03-01" });
        let ok = tokio::task::spawn_blocking({
            let c = client.clone();
            let a = args.as_object().unwrap().clone();
            move || c.call_read("context", &a)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ok["context"]["as_of"], json!("2026-03-01"));
        assert_eq!(ok["context"]["cost"]["elapsed_ms"], json!(1.25));

        let bad_args = json!({ "query": "tls", "as_of": "not-a-date" });
        let err = tokio::task::spawn_blocking(move || {
            client.call_read("context", bad_args.as_object().unwrap())
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(err, AppError::InvalidArguments(_)));

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    struct AsyncWatchTestDispatcher;
    impl AppDispatcher for AsyncWatchTestDispatcher {
        fn call_read(&self, verb: &str, _args: &Map<String, Value>) -> Result<Value, AppError> {
            if verb == "watch" {
                return Err(AppError::InvalidArguments(
                    "async watch fast-path must not fall through to spawn_blocking".to_owned(),
                ));
            }
            Ok(json!({ "overview": { "ok": true } }))
        }
        fn call_mutation(
            &self,
            verb: &str,
            _args: &Map<String, Value>,
        ) -> Result<IdempotentOutcome, AppError> {
            Err(AppError::Unsupported(verb.to_owned()))
        }
    }

    #[tokio::test]
    async fn wave51a_async_watch_does_not_starve_blocking_pool_and_wakes_on_generation() {
        let dir = std::env::temp_dir().join(format!("tb-ipc-w51a-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("w51a-watch.sock");
        let (gen_tx, gen_rx) = watch::channel(1u64);
        let disp: Arc<dyn AppDispatcher> = Arc::new(AsyncWatchTestDispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let _ =
                serve_unix_socket_with_events_and_watch(&sock_c, disp, None, Some(gen_rx)).await;
        });
        wait_for_socket_file(&sock).await;

        let mut watchers = Vec::new();
        for i in 0..36u64 {
            let s = sock.clone();
            watchers.push(tokio::spawn(async move {
                let mut stream = UnixStream::connect(&s).await.unwrap();
                let req = json!({ "id": i + 1, "read": "watch", "since_generation": 1, "timeout_ms": 5000 });
                write_async_frame(&mut stream, &req).await.unwrap();
                let raw = read_async_frame(&mut stream).await.unwrap().unwrap();
                serde_json::from_slice::<Value>(&raw).unwrap()
            }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let t0 = std::time::Instant::now();
        let client = IpcClient::new(sock.clone());
        let ov = tokio::task::spawn_blocking(move || client.call_read("overview", &Map::new()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ov["overview"]["ok"], json!(true));
        assert!(t0.elapsed() < Duration::from_millis(500));

        gen_tx.send(2).unwrap();
        for handle in watchers {
            let reply = tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("watcher timed out")
                .unwrap();
            assert_eq!(reply["result"]["watch"]["changed"], json!(true));
            assert_eq!(reply["result"]["watch"]["generation"], json!(2));
        }

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wave51a_ipc_connection_cap_enforced_by_semaphore() {
        let dir = std::env::temp_dir().join(format!("tb-ipc-w51a-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("w51a-cap.sock");
        let disp: Arc<dyn AppDispatcher> = Arc::new(AsyncWatchTestDispatcher);
        let sock_c = sock.clone();
        let srv = tokio::spawn(async move {
            let (ctx, _guard) = SocketServerCtx::new(disp, None, None, 4);
            let _ = serve_unix_socket_inner(&sock_c, ctx, 2).await;
        });
        wait_for_socket_file(&sock).await;

        let c1 = UnixStream::connect(&sock).await.unwrap();
        let c2 = UnixStream::connect(&sock).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let mut c3 = UnixStream::connect(&sock).await.unwrap();
        let probe = tokio::time::timeout(Duration::from_secs(1), read_async_frame(&mut c3))
            .await
            .expect("3rd connection should close promptly");
        assert!(matches!(probe, Ok(None) | Err(_)), "got: {probe:?}");

        drop(c1);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let client = IpcClient::new(sock.clone());
        let ok = tokio::task::spawn_blocking(move || client.call_read("overview", &Map::new()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ok["overview"]["ok"], json!(true));

        drop(c2);
        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wave51a_resource_event_bridge_propagates_lagged_callback() {
        let dir = std::env::temp_dir().join(format!("tb-ipc-w51a-lag-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("w51a-lag.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _sub = read_async_frame(&mut stream).await.unwrap().unwrap();
            write_async_frame(
                &mut stream,
                &json!({ "type": "subscribed", "id": 1, "stream": "resources" }),
            )
            .await
            .unwrap();
            write_async_frame(
                &mut stream,
                &json!({ "type": "event", "stream": "resources", "lagged": 7 }),
            )
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let initial = connect_resource_event_stream(&sock).await.unwrap();
        let cancel = CancellationToken::new();
        let lagged_total = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let lagged_cb = Arc::clone(&lagged_total);
        let bridge = spawn_resource_event_bridge_events(
            sock.clone(),
            Some(initial),
            cancel.clone(),
            move |ev| {
                if let ResourceBridgeEvent::Lagged(skipped) = ev {
                    lagged_cb.fetch_add(skipped, std::sync::atomic::Ordering::SeqCst);
                }
            },
        );

        for _ in 0..40 {
            if lagged_total.load(std::sync::atomic::Ordering::SeqCst) == 7 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lagged_total.load(std::sync::atomic::Ordering::SeqCst), 7);

        cancel.cancel();
        let _ = bridge.await;
        let _ = server.await;
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave51b_ipc_trace_envelope_stripped_from_args_and_formatted_as_jsonl() {
        struct TraceCheckingDispatcher;
        impl AppDispatcher for TraceCheckingDispatcher {
            fn call_read(&self, _verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
                if args.contains_key(TRACE_ENVELOPE_KEY) {
                    return Err(AppError::InvalidArguments(
                        "_trace must be stripped before dispatching to AppDispatcher".to_owned(),
                    ));
                }
                Ok(json!({ "seen_path": args.get("path") }))
            }
            fn call_mutation(
                &self,
                verb: &str,
                _args: &Map<String, Value>,
            ) -> Result<IdempotentOutcome, AppError> {
                Err(AppError::Unsupported(verb.to_owned()))
            }
        }

        let client = IpcClient::new(PathBuf::from("/tmp/unused.sock")).with_principal("hermes");
        let args = json!({ "path": "notes/a.md" }).as_object().unwrap().clone();
        let frame = client.build_request_frame("read", "content", &args);
        let meta = extract_trace_meta(frame.as_object().unwrap());
        assert_eq!(meta.principal.as_deref(), Some("hermes"));
        assert!(meta.trace_id.as_deref().unwrap().starts_with("ipc-"));

        let reply = dispatch_wire_frame(&TraceCheckingDispatcher, &frame);
        assert_eq!(reply["type"], "response");
        assert_eq!(reply["result"]["seen_path"], "notes/a.md");

        let line = format_ipc_wide_event(&IpcLogRecord {
            verb: "content",
            trace: &meta,
            outcome: "error",
            elapsed_ms: 12,
            detail: Some("not found"),
        });
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["schema"], "2brain.log/v1");
        assert_eq!(parsed["component"], "ipc");
        assert_eq!(parsed["principal"], "hermes");
        assert_eq!(parsed["verb"], "content");
        assert_eq!(parsed["outcome"], "error");
        assert!(jittered_backoff(Duration::from_millis(200)) >= Duration::from_millis(200));

        // Active HTTP trace_ctx propagates directly into IPC `_trace.trace_id`.
        let propagated = tb_app::trace_ctx::with_trace_id(Some("http-99-7".to_owned()), || {
            client.build_request_frame("mutation", "write_file", &args)
        });
        let prop_meta = extract_trace_meta(propagated.as_object().unwrap());
        assert_eq!(prop_meta.trace_id.as_deref(), Some("http-99-7"));
        assert_eq!(prop_meta.principal.as_deref(), Some("hermes"));
    }
}
