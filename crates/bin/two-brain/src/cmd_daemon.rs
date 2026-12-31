//! Daemon lifecycle (`daemon start/status`), bounded Tokio runtime (`build_daemon_runtime`),
//! isolated `"2brain-watcher"` thread, MCP launch (`stdio` + Streamable HTTP), hybrid model
//! config/loading, and single-FD `O_NOFOLLOW` bounded file readers.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand};
use notify::{RecursiveMode, Watcher};
use tb_app::{App, AppDispatcher, FeedbackStorePort, RunReceiptStorePort, TaskStorePort};
use tb_ipc::IpcClient;
use tb_journal::{FileFeedbackStore, FileOutcomeStore, FileTaskStore, RunReceiptStore};
use tb_mcp::{
    AuditRecorder, EgressPolicy, HttpServerConfig, LaunchPolicy, PayloadMode, ResourceUpdateHub,
    TwoBrainMcp,
};

/// Optional CLI flags enabling the resident F16 hybrid reranker with idle-TTL eviction
/// (`--features hybrid-rerank`, off by default).
#[derive(Debug, Clone, Default, Args)]
pub(crate) struct HybridCliArgs {
    /// Path to a JSON static embedding table (`{dim, vectors: {token: [f32; dim]}}`).
    #[arg(long = "hybrid-model")]
    pub(crate) model: Option<PathBuf>,
    /// Semantic blend weight alpha in `[0.0, 1.0]` (default: `0.25`).
    #[arg(long = "hybrid-alpha")]
    pub(crate) alpha: Option<f64>,
    /// Derive continuous query-conditioned alpha from `QueryClass` instead of fixed alpha.
    #[arg(long = "hybrid-auto-alpha")]
    pub(crate) auto_alpha: bool,
    /// BM25 candidate pool size to rerank (default: `32`).
    #[arg(long = "hybrid-pool")]
    pub(crate) pool: Option<usize>,
    /// Idle TTL in seconds before resident F16 document vectors are evicted (`0` disables eviction; default: `1800` = 30m).
    #[arg(long = "hybrid-idle-ttl-secs")]
    pub(crate) idle_ttl_secs: Option<u64>,
    /// Hard RAM ceiling in MiB for static vocabulary + packed F16 document vectors (default: `32`).
    #[arg(long = "hybrid-max-ram-mib")]
    pub(crate) max_ram_mib: Option<usize>,
    /// Disable the `SEM-48` negation polarity guard (ablation only).
    #[arg(long = "hybrid-no-negation-guard")]
    pub(crate) no_negation_guard: bool,
    /// Enable first-stage dense semantic recall + Reciprocal Rank Fusion (RRF) alongside BM25.
    #[arg(long = "semantic-recall")]
    pub(crate) semantic_recall: bool,
    /// Maximum first-stage semantic recall candidates per query (`>= 1`, default: `25`; requires `--semantic-recall`).
    #[arg(long = "recall-top-k")]
    pub(crate) recall_top_k: Option<usize>,
    /// Minimum cosine similarity in `[0.0, 1.0]` for semantic recall admission (default: `0.25`; requires `--semantic-recall`).
    #[arg(long = "recall-min-cos")]
    pub(crate) recall_min_cos: Option<f64>,
    /// Reciprocal Rank Fusion smoothing constant `k > 0` (default: `60.0`; requires `--semantic-recall`).
    #[arg(long = "rrf-k")]
    pub(crate) rrf_k: Option<f64>,
}

impl HybridCliArgs {
    pub(crate) fn has_any_flag(&self) -> bool {
        self.model.is_some()
            || self.alpha.is_some()
            || self.auto_alpha
            || self.pool.is_some()
            || self.idle_ttl_secs.is_some()
            || self.max_ram_mib.is_some()
            || self.no_negation_guard
            || self.semantic_recall
            || self.recall_top_k.is_some()
            || self.recall_min_cos.is_some()
            || self.rrf_k.is_some()
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Start the workspace daemon listening on `$2BRAIN_HOME/engine/run/<slug>.sock`.
    Start {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Optional hybrid static-embedding reranker flags (`--features hybrid-rerank`).
        #[command(flatten)]
        hybrid: HybridCliArgs,
    },
    /// Print the expected socket path and connectivity status for a workspace.
    Status {
        /// Path to the workspace directory.
        workspace: PathBuf,
    },
}

type PublishedSnapshotCursor = (
    tb_contracts::Generation,
    std::collections::BTreeMap<tb_contracts::Locator, tb_contracts::RevisionDigest>,
);

pub(crate) fn snapshot_digest_cursor(snap: &tb_app::VaultSnapshot) -> PublishedSnapshotCursor {
    (
        snap.generation,
        snap.files
            .iter()
            .map(|(loc, f)| (loc.clone(), f.sha256))
            .collect(),
    )
}

#[derive(Clone)]
pub(crate) enum SnapshotEventSink {
    Ipc(tb_ipc::IpcEventHub),
    Hub(ResourceUpdateHub),
}

impl SnapshotEventSink {
    fn emit(&self, changed: &[tb_contracts::Locator]) {
        match self {
            Self::Ipc(events) => events.publish_locators(changed),
            Self::Hub(hub) => {
                for loc in changed {
                    hub.notify_locator(loc);
                }
            }
        }
    }
}

pub(crate) fn publish_snapshot_delta(
    app: &App<tb_fs_git::FsWorkspaceStore>,
    last_published: &std::sync::Mutex<PublishedSnapshotCursor>,
    sink: &SnapshotEventSink,
) {
    let changed = {
        let Ok(mut guard) = last_published.lock() else {
            return;
        };
        let current = app.snapshot();
        if current.generation <= guard.0 {
            return;
        }
        let delta = diff_changed_locators_from_digests(&guard.1, &current);
        *guard = snapshot_digest_cursor(&current);
        delta
    };
    if !changed.is_empty() {
        sink.emit(&changed);
    }
}

pub(crate) struct EventNotifyingDispatcher {
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    last_published: Arc<std::sync::Mutex<PublishedSnapshotCursor>>,
    sink: SnapshotEventSink,
}

impl EventNotifyingDispatcher {
    pub(crate) fn for_ipc(
        app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
        last_published: Arc<std::sync::Mutex<PublishedSnapshotCursor>>,
        events: tb_ipc::IpcEventHub,
    ) -> Self {
        Self {
            app,
            last_published,
            sink: SnapshotEventSink::Ipc(events),
        }
    }

    pub(crate) fn for_hub(
        app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
        last_published: Arc<std::sync::Mutex<PublishedSnapshotCursor>>,
        hub: ResourceUpdateHub,
    ) -> Self {
        Self {
            app,
            last_published,
            sink: SnapshotEventSink::Hub(hub),
        }
    }
}

impl AppDispatcher for EventNotifyingDispatcher {
    fn call_read(
        &self,
        verb: &str,
        args: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, tb_app::AppError> {
        self.app.call_read(verb, args)
    }

    fn call_mutation(
        &self,
        verb: &str,
        args: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<tb_app::IdempotentOutcome, tb_app::AppError> {
        let res = self.app.call_mutation(verb, args);
        let may_have_mutated = match &res {
            Ok(outcome) => !outcome.replayed,
            Err(tb_app::AppError::OutcomeUnknown(_)) => true,
            Err(_) => false,
        };
        if may_have_mutated {
            publish_snapshot_delta(&self.app, &self.last_published, &self.sink);
        }
        res
    }

    fn local_snapshot(&self) -> Option<Arc<tb_app::VaultSnapshot>> {
        self.app.local_snapshot()
    }
}

#[cfg(feature = "hybrid-rerank")]
pub(crate) struct PreparedHybridConfig {
    model: Arc<tb_search::hybrid::StaticEmbeddingModel>,
    config: tb_search::hybrid::HybridRerankConfig,
}

pub(crate) const MAX_HYBRID_MODEL_FILE_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB bounded file cap (Rule #16)

pub(crate) fn format_mcp_info_tools_line(catalog: &tb_mcp::CatalogSummary) -> String {
    let core_mut = catalog.mutations + catalog.composition + catalog.workspace_shape;
    format!(
        "{} core ({} read-only, {} mutating) + {} cognitive (--allow-cognitive) + {} ingest (--allow-ingest) + {} workflow (--allow-workflows); modes: full (default) | concise | facade",
        catalog.core_total,
        catalog.readonly,
        core_mut,
        catalog.cognitive,
        catalog.ingest,
        catalog.workflows,
    )
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HybridModelVectorsJson {
    pub(crate) dim: usize,
    pub(crate) vectors: std::collections::BTreeMap<String, Vec<f32>>,
    #[serde(default = "default_true_hybrid")]
    #[cfg_attr(
        not(feature = "hybrid-rerank"),
        expect(
            dead_code,
            reason = "deserialized for strict schema validation even when hybrid-rerank feature is disabled"
        )
    )]
    pub(crate) use_char_ngram_fallback: bool,
}

fn default_true_hybrid() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ValidatedSemanticRecallArgs {
    pub(crate) enabled: bool,
    pub(crate) top_k: usize,
    pub(crate) min_cosine: f64,
    pub(crate) rrf_k: f64,
}

pub(crate) fn validate_semantic_recall_args(
    enabled: bool,
    top_k: Option<usize>,
    min_cos: Option<f64>,
    rrf_k: Option<f64>,
) -> Result<ValidatedSemanticRecallArgs, String> {
    if !enabled && (top_k.is_some() || min_cos.is_some() || rrf_k.is_some()) {
        return Err(
            "--recall-top-k, --recall-min-cos, and --rrf-k require --semantic-recall".to_owned(),
        );
    }
    let resolved_top_k = top_k.unwrap_or(25);
    let resolved_min_cos = min_cos.unwrap_or(0.25);
    let resolved_rrf_k = rrf_k.unwrap_or(60.0);
    if resolved_top_k == 0 {
        return Err("invalid --recall-top-k '0' (must be >= 1)".to_owned());
    }
    if !resolved_min_cos.is_finite() || !(0.0..=1.0).contains(&resolved_min_cos) {
        return Err(format!(
            "invalid --recall-min-cos '{resolved_min_cos}' (must be finite in [0.0, 1.0])"
        ));
    }
    if !resolved_rrf_k.is_finite() || resolved_rrf_k <= 0.0 {
        return Err(format!(
            "invalid --rrf-k '{resolved_rrf_k}' (must be finite and > 0.0)"
        ));
    }
    #[cfg(feature = "hybrid-rerank")]
    {
        let cfg = tb_search::hybrid::SemanticRecallConfig {
            enabled,
            top_k: resolved_top_k,
            min_cosine: resolved_min_cos,
            rrf_k: resolved_rrf_k,
        };
        cfg.validate()?;
    }
    Ok(ValidatedSemanticRecallArgs {
        enabled,
        top_k: resolved_top_k,
        min_cosine: resolved_min_cos,
        rrf_k: resolved_rrf_k,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors clap CLI hybrid-eval flags validated symmetrically across serving and offline eval"
)]
pub(crate) fn validate_hybrid_eval_args(
    alpha: Option<f64>,
    auto_alpha: bool,
    pool: usize,
    max_ram_mib: usize,
    semantic_recall: bool,
    recall_top_k: Option<usize>,
    recall_min_cos: Option<f64>,
    rrf_k: Option<f64>,
) -> Result<(f64, usize, ValidatedSemanticRecallArgs), String> {
    if alpha.is_some() && auto_alpha {
        return Err("--alpha and --auto-alpha cannot be combined".to_owned());
    }
    let resolved_alpha = alpha.unwrap_or(0.25);
    if !resolved_alpha.is_finite() || !(0.0..=1.0).contains(&resolved_alpha) {
        return Err(format!(
            "invalid --alpha '{resolved_alpha}' (must be finite in [0.0, 1.0])"
        ));
    }
    if pool == 0 {
        return Err("invalid --pool '0' (must be >= 1)".to_owned());
    }
    if max_ram_mib == 0 {
        return Err("invalid --max-ram-mib '0' (must be >= 1)".to_owned());
    }
    let max_ram_bytes = max_ram_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| format!("--max-ram-mib '{max_ram_mib}' overflows usize"))?;
    let recall =
        validate_semantic_recall_args(semantic_recall, recall_top_k, recall_min_cos, rrf_k)?;
    Ok((resolved_alpha, max_ram_bytes, recall))
}

pub(crate) const MAX_CLI_JSON_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_ENRICH_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Open a regular file strictly via single-FD `openat(O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)`
/// and `fstat` regular-file/size checks (Rule #16 / #36 / #39: zero path-to-FD TOCTOU, no symlink
/// traversal, and no FIFO blocking). Returns `Ok(None)` strictly on `ENOENT` (dangling symlinks
/// still fail closed with `ELOOP`).
fn open_regular_file_nofollow_bounded_optional(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<(std::fs::File, u64)>, String> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};

    let fd = match openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(err) => {
            return Err(format!(
                "error opening {label} '{}' (symlinks are forbidden): {err}",
                path.display()
            ));
        }
    };
    let stat = fstat(&fd)
        .map_err(|err| format!("error inspecting {label} '{}': {err}", path.display()))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!(
            "{label} '{}' must be a regular file",
            path.display()
        ));
    }
    let Ok(file_size) = u64::try_from(stat.st_size) else {
        return Err(format!(
            "{label} '{}' ({} bytes) exceeds {} byte file size cap",
            path.display(),
            stat.st_size,
            max_bytes
        ));
    };
    if file_size > max_bytes {
        return Err(format!(
            "{label} '{}' ({file_size} bytes) exceeds {max_bytes} byte file size cap",
            path.display(),
        ));
    }
    Ok(Some((std::fs::File::from(fd), file_size)))
}

/// Open a regular file strictly via single-FD `openat(O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)`
/// and `fstat` regular-file/size checks (Rule #16 / #36: zero path-to-FD TOCTOU, no symlink traversal,
/// and no FIFO blocking).
pub(crate) fn open_regular_file_nofollow_bounded(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<(std::fs::File, u64), String> {
    match open_regular_file_nofollow_bounded_optional(path, max_bytes, label)? {
        Some(pair) => Ok(pair),
        None => Err(format!(
            "error opening {label} '{}' (symlinks are forbidden): {}",
            path.display(),
            rustix::io::Errno::NOENT
        )),
    }
}

struct BoundedReader<R> {
    inner: R,
    max_bytes: u64,
    bytes_read: u64,
    label: String,
}

impl<R> BoundedReader<R> {
    fn new(inner: R, max_bytes: u64, label: String) -> Self {
        Self {
            inner,
            max_bytes,
            bytes_read: 0,
            label,
        }
    }
}

impl<R: std::io::Read> std::io::Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        if self.bytes_read > self.max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{} exceeds {} byte file size cap",
                    self.label, self.max_bytes
                ),
            ));
        }
        Ok(n)
    }
}

pub(crate) fn read_regular_file_to_string_nofollow_optional(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<String>, String> {
    use std::io::Read;

    let Some((file, size_hint)) =
        open_regular_file_nofollow_bounded_optional(path, max_bytes, label)?
    else {
        return Ok(None);
    };
    let mut reader = BoundedReader::new(
        file.take(max_bytes.saturating_add(1)),
        max_bytes,
        format!("{label} '{}'", path.display()),
    );
    let cap = usize::try_from(size_hint.min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    reader
        .read_to_end(&mut buf)
        .map_err(|err| format!("error reading {label} '{}': {err}", path.display()))?;
    String::from_utf8(buf).map(Some).map_err(|err| {
        format!(
            "error decoding {label} '{}' as UTF-8: {err}",
            path.display()
        )
    })
}

pub(crate) fn read_regular_file_to_string_nofollow(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<String, String> {
    match read_regular_file_to_string_nofollow_optional(path, max_bytes, label)? {
        Some(raw) => Ok(raw),
        None => Err(format!(
            "error opening {label} '{}' (symlinks are forbidden): {}",
            path.display(),
            rustix::io::Errno::NOENT
        )),
    }
}

fn read_prefix_up_to<R: std::io::Read>(
    reader: &mut R,
    max_len: usize,
) -> Result<Vec<u8>, std::io::Error> {
    let mut prefix = vec![0u8; max_len];
    let mut filled = 0usize;
    while filled < max_len {
        match reader.read(&mut prefix[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    prefix.truncate(filled);
    Ok(prefix)
}

#[cfg(any(test, not(feature = "hybrid-rerank")))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "tested directly for legacy JSON path regressions")
)]
pub(crate) fn read_hybrid_model_file_json(
    model_path: &std::path::Path,
) -> Result<HybridModelVectorsJson, String> {
    read_hybrid_model_file_json_with_cap(model_path, MAX_HYBRID_MODEL_FILE_BYTES)
}

#[cfg(any(test, not(feature = "hybrid-rerank")))]
pub(crate) fn read_hybrid_model_file_json_with_cap(
    model_path: &std::path::Path,
    max_bytes: u64,
) -> Result<HybridModelVectorsJson, String> {
    let raw = read_regular_file_to_string_nofollow(model_path, max_bytes, "hybrid model")?;
    let mv: HybridModelVectorsJson = serde_json::from_str(&raw)
        .map_err(|err| format!("error parsing hybrid model JSON: {err}"))?;
    if mv.dim == 0 || mv.vectors.is_empty() {
        return Err("hybrid model JSON must declare dim >= 1 and non-empty vectors".to_owned());
    }
    Ok(mv)
}

/// Validate a hybrid model file (either streaming binary `TBVEC\x00\x01` or legacy JSON) via
/// single-FD `O_NOFOLLOW` open + bounded reader. Used both in `#[cfg(not(feature = "hybrid-rerank"))]`
/// preflight checks and unit tests.
#[cfg_attr(
    feature = "hybrid-rerank",
    cfg_attr(
        not(test),
        expect(dead_code, reason = "used by non-hybrid builds and unit tests")
    )
)]
pub(crate) fn validate_hybrid_model_file_with_cap(
    model_path: &std::path::Path,
    max_bytes: u64,
    max_ram_bytes: usize,
) -> Result<(), String> {
    use std::io::{BufReader, Cursor, Read};

    let (file, size_hint) =
        open_regular_file_nofollow_bounded(model_path, max_bytes, "hybrid model")?;
    let mut reader = BufReader::with_capacity(
        64 * 1024,
        BoundedReader::new(
            file.take(max_bytes.saturating_add(1)),
            max_bytes,
            format!("hybrid model '{}'", model_path.display()),
        ),
    );
    let prefix =
        read_prefix_up_to(&mut reader, tb_search::tbvec::TBVEC_MAGIC_V1.len()).map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;

    if prefix.as_slice() == tb_search::tbvec::TBVEC_MAGIC_V1 {
        let chained = Cursor::new(prefix).chain(reader);
        tb_search::tbvec::validate_tbvec_header_and_stream(chained, max_ram_bytes)
            .map_err(|err| format!("hybrid model TBVEC validation error: {err}"))?;
        return Ok(());
    }
    if prefix.starts_with(b"TBVEC") {
        return Err("unsupported TBVEC format version".to_owned());
    }

    let cap = usize::try_from(size_hint.min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    Cursor::new(prefix)
        .chain(reader)
        .read_to_end(&mut buf)
        .map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;
    let raw = String::from_utf8(buf).map_err(|err| {
        format!(
            "error decoding hybrid model '{}' as UTF-8: {err}",
            model_path.display()
        )
    })?;
    let mv: HybridModelVectorsJson = serde_json::from_str(&raw)
        .map_err(|err| format!("error parsing hybrid model JSON: {err}"))?;
    if mv.dim == 0 || mv.vectors.is_empty() {
        return Err("hybrid model JSON must declare dim >= 1 and non-empty vectors".to_owned());
    }
    Ok(())
}

#[cfg(feature = "hybrid-rerank")]
pub(crate) fn load_hybrid_model_file(
    model_path: &std::path::Path,
    max_ram_bytes: usize,
) -> Result<tb_search::hybrid::StaticEmbeddingModel, String> {
    load_hybrid_model_file_with_cap(model_path, MAX_HYBRID_MODEL_FILE_BYTES, max_ram_bytes)
}

#[cfg(feature = "hybrid-rerank")]
pub(crate) fn load_hybrid_model_file_with_cap(
    model_path: &std::path::Path,
    max_bytes: u64,
    max_ram_bytes: usize,
) -> Result<tb_search::hybrid::StaticEmbeddingModel, String> {
    use std::io::{BufReader, Cursor, Read};

    let (file, size_hint) =
        open_regular_file_nofollow_bounded(model_path, max_bytes, "hybrid model")?;
    let mut reader = BufReader::with_capacity(
        64 * 1024,
        BoundedReader::new(
            file.take(max_bytes.saturating_add(1)),
            max_bytes,
            format!("hybrid model '{}'", model_path.display()),
        ),
    );
    let prefix =
        read_prefix_up_to(&mut reader, tb_search::tbvec::TBVEC_MAGIC_V1.len()).map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;

    if prefix.as_slice() == tb_search::tbvec::TBVEC_MAGIC_V1 {
        // Zero-copy streaming decode straight into the flat f16 slab (0 full-file JSON buffer).
        let chained = Cursor::new(prefix).chain(reader);
        return tb_search::hybrid::StaticEmbeddingModel::from_tbvec_reader(chained, max_ram_bytes)
            .map_err(|err| format!("hybrid model validation error: {err}"));
    }
    if prefix.starts_with(b"TBVEC") {
        return Err("unsupported TBVEC format version".to_owned());
    }

    let cap = usize::try_from(size_hint.min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(cap);
    Cursor::new(prefix)
        .chain(reader)
        .read_to_end(&mut buf)
        .map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;
    let raw = String::from_utf8(buf).map_err(|err| {
        format!(
            "error decoding hybrid model '{}' as UTF-8: {err}",
            model_path.display()
        )
    })?;
    let mv: HybridModelVectorsJson = serde_json::from_str(&raw)
        .map_err(|err| format!("error parsing hybrid model JSON: {err}"))?;
    if mv.dim == 0 || mv.vectors.is_empty() {
        return Err("hybrid model JSON must declare dim >= 1 and non-empty vectors".to_owned());
    }
    tb_search::hybrid::StaticEmbeddingModel::from_vectors(
        mv.dim,
        mv.vectors,
        mv.use_char_ngram_fallback,
        max_ram_bytes,
    )
    .map_err(|err| format!("hybrid model validation error: {err}"))
}

#[cfg(not(feature = "hybrid-rerank"))]
pub(crate) struct PreparedHybridConfig;

#[cfg(feature = "hybrid-rerank")]
pub(crate) fn prepare_hybrid_cli_config(
    hybrid: &HybridCliArgs,
) -> Result<Option<PreparedHybridConfig>, String> {
    use tb_search::hybrid::{
        DEFAULT_HYBRID_IDLE_TTL_SECS, HybridRerankConfig, SemanticRecallConfig,
    };

    if !hybrid.has_any_flag() {
        return Ok(None);
    }
    let Some(model_path) = hybrid.model.as_deref() else {
        return Err(
            "--hybrid-* / --semantic-recall flags require --hybrid-model <path>".to_owned(),
        );
    };
    if hybrid.alpha.is_some() && hybrid.auto_alpha {
        return Err("--hybrid-alpha and --hybrid-auto-alpha cannot be combined".to_owned());
    }
    let alpha = hybrid.alpha.unwrap_or(0.25);
    if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
        return Err(format!(
            "invalid --hybrid-alpha '{alpha}' (must be finite in [0.0, 1.0])"
        ));
    }
    let pool = hybrid.pool.unwrap_or(32);
    if pool == 0 {
        return Err("invalid --hybrid-pool '0' (must be >= 1)".to_owned());
    }
    let max_ram_mib = hybrid.max_ram_mib.unwrap_or(32);
    if max_ram_mib == 0 {
        return Err("invalid --hybrid-max-ram-mib '0' (must be >= 1)".to_owned());
    }
    let max_ram_bytes = max_ram_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| format!("--hybrid-max-ram-mib '{max_ram_mib}' overflows usize"))?;
    let recall = validate_semantic_recall_args(
        hybrid.semantic_recall,
        hybrid.recall_top_k,
        hybrid.recall_min_cos,
        hybrid.rrf_k,
    )?;
    let idle_ttl_secs = hybrid.idle_ttl_secs.unwrap_or(DEFAULT_HYBRID_IDLE_TTL_SECS);
    let model = load_hybrid_model_file(model_path, max_ram_bytes)?;

    Ok(Some(PreparedHybridConfig {
        model: Arc::new(model),
        config: HybridRerankConfig {
            alpha,
            candidate_pool: pool,
            negation_guard: !hybrid.no_negation_guard,
            auto_alpha: hybrid.auto_alpha,
            max_ram_bytes,
            idle_ttl_secs,
            semantic_recall: SemanticRecallConfig {
                enabled: recall.enabled,
                top_k: recall.top_k,
                min_cosine: recall.min_cosine,
                rrf_k: recall.rrf_k,
            },
        },
    }))
}

#[cfg(not(feature = "hybrid-rerank"))]
pub(crate) fn prepare_hybrid_cli_config(
    hybrid: &HybridCliArgs,
) -> Result<Option<PreparedHybridConfig>, String> {
    if hybrid.has_any_flag() {
        return Err(
            "--hybrid-model / --hybrid-* / --semantic-recall flags require building with `--features hybrid-rerank`"
                .to_owned(),
        );
    }
    Ok(None)
}

#[cfg(feature = "hybrid-rerank")]
fn apply_prepared_hybrid(
    app: &App<tb_fs_git::FsWorkspaceStore>,
    prepared: Option<PreparedHybridConfig>,
) -> Result<Option<u64>, String> {
    let Some(prep) = prepared else {
        return Ok(None);
    };
    let snap = app.snapshot();
    let est =
        tb_search::hybrid::HybridDocVectors::estimated_total_bytes(&prep.model, snap.files.len());
    if est > prep.config.max_ram_bytes {
        return Err(format!(
            "hybrid model + {} workspace notes estimate {est} bytes, exceeding --hybrid-max-ram-mib budget ({} bytes)",
            snap.files.len(),
            prep.config.max_ram_bytes
        ));
    }
    let ttl = prep.config.idle_ttl_secs;
    app.configure_hybrid_reranker(prep.model, prep.config);
    Ok((ttl > 0).then_some(ttl))
}

#[cfg(not(feature = "hybrid-rerank"))]
fn apply_prepared_hybrid(
    _app: &App<tb_fs_git::FsWorkspaceStore>,
    _prepared: Option<PreparedHybridConfig>,
) -> Result<Option<u64>, String> {
    Ok(None)
}

#[cfg(feature = "hybrid-rerank")]
fn spawn_hybrid_idle_sweeper(
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    idle_ttl_secs: u64,
) -> tokio::task::JoinHandle<()> {
    let interval_secs = (idle_ttl_secs / 4).clamp(1, 60);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let _ = app.evict_idle_hybrid_vectors();
        }
    })
}

#[cfg(not(feature = "hybrid-rerank"))]
fn spawn_hybrid_idle_sweeper(
    _app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    _idle_ttl_secs: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async {})
}

fn init_app_with_stores_or_exit(
    canonical: &std::path::Path,
) -> (
    Arc<App<tb_fs_git::FsWorkspaceStore>>,
    Arc<dyn TaskStorePort>,
) {
    let (store, snapshot) = match tb_fs_git::load_snapshot(canonical) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", canonical.display());
            std::process::exit(1);
        }
    };
    let outcomes = Arc::new(FileOutcomeStore::for_workspace(canonical));
    let task_store: Arc<dyn TaskStorePort> = Arc::new(FileTaskStore::for_workspace(canonical));
    let run_receipt_store: Arc<dyn RunReceiptStorePort> =
        Arc::new(RunReceiptStore::for_workspace(canonical));
    let feedback_store: Arc<dyn FeedbackStorePort> =
        Arc::new(FileFeedbackStore::for_workspace(canonical));
    let app = match App::with_outcomes(store, snapshot, outcomes)
        .with_task_store(Arc::clone(&task_store))
        .with_run_receipt_store(run_receipt_store)
        .with_feedback_store(feedback_store)
    {
        Ok(a) => Arc::new(a),
        Err(err) => {
            eprintln!("error loading feedback store: {err}");
            std::process::exit(1);
        }
    };
    (app, task_store)
}

const OUTCOME_AUTO_COMPACT_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

fn outcome_quota_fields(workspace: &std::path::Path) -> serde_json::Value {
    let root = tb_journal::outcome_registry_root(workspace);
    let reg = tb_journal::open_registry(&root);
    if !reg.is_enabled() {
        return serde_json::json!({ "enabled": false });
    }
    let (records, bytes) = reg.usage().unwrap_or((0, 0));
    let quota = reg.effective_quota().unwrap_or_default();
    let rec_pct = tb_journal::quota_pct(
        u64::try_from(records).unwrap_or(u64::MAX),
        u64::try_from(quota.max_records).unwrap_or(u64::MAX),
    );
    let byte_pct = tb_journal::quota_pct(bytes, quota.max_bytes);
    serde_json::json!({
        "enabled": true,
        "live_records": records,
        "total_bytes": bytes,
        "record_quota_pct": rec_pct,
        "byte_quota_pct": byte_pct,
    })
}

fn spawn_outcome_auto_compactor(workspace: PathBuf) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(OUTCOME_AUTO_COMPACT_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let root = workspace.clone();
            match tokio::task::spawn_blocking(move || {
                let pruned = tb_journal::auto_compact_outcome_registry(&root)?;
                Ok::<_, String>((pruned, outcome_quota_fields(&root)))
            })
            .await
            {
                Ok(Ok((pruned, quota))) => {
                    crate::daemon_log::emit_daemon_event(
                        "daemon.outcome_compaction",
                        serde_json::json!({
                            "trigger": "periodic",
                            "outcome": "ok",
                            "pruned": pruned,
                            "quota": quota,
                        }),
                    );
                }
                Ok(Err(err)) => {
                    crate::daemon_log::emit_daemon_event(
                        "daemon.outcome_compaction",
                        serde_json::json!({ "trigger": "periodic", "outcome": "error", "error": err }),
                    );
                }
                Err(err) => {
                    crate::daemon_log::emit_daemon_event(
                        "daemon.outcome_compaction",
                        serde_json::json!({ "trigger": "periodic", "outcome": "panic", "error": err.to_string() }),
                    );
                }
            }
        }
    })
}

async fn serve_daemon_with_workers(
    canonical: PathBuf,
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    hybrid_sweep_ttl: Option<u64>,
) -> Result<(), tb_ipc::IpcError> {
    let (gen_tx, gen_rx) = tokio::sync::watch::channel(app.generation().0);
    app.register_generation_listener(Arc::new(move |next_gen| {
        let _ = gen_tx.send(next_gen);
    }));
    let sock_path = tb_ipc::socket_path_for(&canonical);
    let event_hub = tb_ipc::IpcEventHub::new();
    let last_published = Arc::new(std::sync::Mutex::new(snapshot_digest_cursor(
        &app.snapshot(),
    )));
    let watch_app = Arc::clone(&app);
    let watch_last = Arc::clone(&last_published);
    let watch_sink = SnapshotEventSink::Ipc(event_hub.clone());
    let (_watcher, refresh_task) = spawn_watcher(
        canonical.clone(),
        Arc::clone(&app),
        Some(Arc::new(move |_loc: &tb_contracts::Locator| {
            publish_snapshot_delta(&watch_app, &watch_last, &watch_sink);
        })),
    )
    .map_err(|err| {
        tb_ipc::IpcError::Protocol(format!("failed to start daemon watcher worker: {err}"))
    })?;
    let hybrid_sweep_task =
        hybrid_sweep_ttl.map(|ttl| spawn_hybrid_idle_sweeper(Arc::clone(&app), ttl));
    let compact_task = spawn_outcome_auto_compactor(canonical);
    let disp: Arc<dyn AppDispatcher> = Arc::new(EventNotifyingDispatcher::for_ipc(
        Arc::clone(&app),
        last_published,
        event_hub.clone(),
    ));
    let snap = app.snapshot();
    crate::daemon_log::emit_daemon_event(
        "daemon.start",
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "socket": sock_path.display().to_string(),
            "notes": snap.files.len(),
            "generation": snap.generation.0,
        }),
    );
    let res = tb_ipc::serve_unix_socket_with_events_and_watch(
        &sock_path,
        disp,
        Some(event_hub),
        Some(gen_rx),
    )
    .await;
    compact_task.abort();
    if let Some(task) = hybrid_sweep_task {
        task.abort();
    }
    refresh_task.abort();
    crate::daemon_log::emit_daemon_event(
        "daemon.shutdown",
        serde_json::json!({
            "outcome": if res.is_ok() { "ok" } else { "error" },
            "error": res.as_ref().err().map(ToString::to_string),
        }),
    );
    res
}

pub(crate) fn run_daemon_start(workspace: &std::path::Path, hybrid: &HybridCliArgs) {
    let prepared_hybrid = match prepare_hybrid_cli_config(hybrid) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let canonical = match std::fs::canonicalize(workspace) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };
    match tb_journal::recover_outcome_registry(&canonical) {
        Ok(rec) => {
            crate::daemon_log::emit_daemon_event(
                "daemon.outcome_recovery",
                serde_json::json!({
                    "outcome": "ok",
                    "rejected": rec.rejected,
                    "unresolved": rec.unresolved,
                    "corrupt": rec.corrupt,
                }),
            );
        }
        Err(err) => {
            crate::daemon_log::emit_daemon_event(
                "daemon.outcome_recovery",
                serde_json::json!({ "outcome": "error", "error": err }),
            );
            eprintln!("error recovering outcome registry: {err}");
            std::process::exit(1);
        }
    }
    log_startup_outcome_compaction(&canonical);

    let (app, _) = init_app_with_stores_or_exit(&canonical);
    let hybrid_sweep_ttl = match apply_prepared_hybrid(&app, prepared_hybrid) {
        Ok(ttl) => ttl,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let runtime = build_daemon_runtime();
    if let Err(err) = runtime.block_on(serve_daemon_with_workers(canonical, app, hybrid_sweep_ttl))
    {
        eprintln!("daemon error: {err}");
        std::process::exit(1);
    }
}

pub(crate) fn run_daemon_status(workspace: &std::path::Path) {
    let canonical = match std::fs::canonicalize(workspace) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace: {err}");
            std::process::exit(1);
        }
    };
    let sock = tb_ipc::socket_path_for(&canonical);
    let client = IpcClient::new(sock.clone());
    match client.call_read("overview", &serde_json::Map::new()) {
        Ok(_) => println!("running: {}", sock.display()),
        Err(_) => {
            println!("stopped: {}", sock.display());
            std::process::exit(4);
        }
    }
}

pub(crate) fn resolve_http_token(
    token_file: Option<&std::path::Path>,
) -> Result<Option<String>, String> {
    if let Some(path) = token_file {
        let raw = read_regular_file_to_string_nofollow(path, 64 * 1024, "HTTP token file")?;
        let token = raw.trim_end_matches(['\r', '\n']).to_owned();
        if token.trim().is_empty() {
            return Err(format!("token file '{}' is empty", path.display()));
        }
        return Ok(Some(token));
    }
    crate::env_config::http_bearer_token()
}

struct FileAuditAdapter {
    log: tb_journal::FileAuditLog,
}

impl AuditRecorder for FileAuditAdapter {
    fn check_ready(&self) -> Result<(), String> {
        self.log
            .check_ready()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn record(
        &self,
        principal: &str,
        tool: &str,
        repo: &str,
        path: &str,
        outcome: &str,
        reason_code: &str,
    ) -> Result<(), String> {
        self.log
            .append(&tb_journal::AuditEntryInput {
                principal,
                tool,
                repo,
                path,
                outcome,
                reason_code,
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

pub(crate) fn load_egress_policy(path: &std::path::Path) -> Result<EgressPolicy, String> {
    let raw = read_regular_file_to_string_nofollow(path, 1024 * 1024, "egress policy")?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

pub(crate) struct McpLaunchArgs {
    pub(crate) socket: Option<PathBuf>,
    pub(crate) in_process: Option<PathBuf>,
    pub(crate) http: Option<SocketAddr>,
    pub(crate) http_token_file: Option<PathBuf>,
    pub(crate) http_allow_hosts: Vec<String>,
    pub(crate) http_allow_origins: Vec<String>,
    pub(crate) http_legacy_sessions: bool,
    pub(crate) allow_mutations: bool,
    pub(crate) allow_composition: bool,
    pub(crate) allow_workspace_shape: bool,
    pub(crate) allow_ingest: bool,
    pub(crate) allow_workflows: bool,
    pub(crate) outcome_registry: bool,
    pub(crate) allow_cognitive: bool,
    pub(crate) require_risk_ack: bool,
    pub(crate) principal: Option<String>,
    pub(crate) tools: String,
    pub(crate) payload: String,
    pub(crate) policy_file: Option<PathBuf>,
    pub(crate) audit_log: Option<PathBuf>,
    pub(crate) hybrid: Box<HybridCliArgs>,
    pub(crate) info: bool,
}

pub(crate) fn run_mcp_command(args: McpLaunchArgs) {
    let McpLaunchArgs {
        socket,
        in_process,
        http,
        http_token_file,
        http_allow_hosts,
        http_allow_origins,
        http_legacy_sessions,
        allow_mutations,
        allow_composition,
        allow_workspace_shape,
        allow_ingest,
        allow_workflows,
        outcome_registry,
        allow_cognitive,
        require_risk_ack,
        principal,
        tools,
        payload,
        policy_file,
        audit_log,
        hybrid,
        info,
    } = args;
    let payload_mode = match PayloadMode::parse(&payload) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let egress = match policy_file {
        Some(ref path) => match load_egress_policy(path) {
            Ok(p) => Some(p),
            Err(err) => {
                eprintln!("error loading --policy '{}': {err}", path.display());
                std::process::exit(2);
            }
        },
        None => None,
    };
    let audit_path = audit_log.or_else(|| {
        egress
            .as_ref()
            .and_then(|e| e.audit_log_path.as_ref())
            .map(PathBuf::from)
    });
    let audit: Option<Arc<dyn AuditRecorder>> = audit_path.map(|p| {
        Arc::new(FileAuditAdapter {
            log: tb_journal::FileAuditLog::new(p),
        }) as Arc<dyn AuditRecorder>
    });
    let tools_mode = match tb_mcp::ToolsMode::parse(&tools) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let effective_mutations =
        allow_mutations || allow_composition || allow_workspace_shape || allow_ingest;
    let policy = LaunchPolicy {
        allow_mutations: effective_mutations,
        allow_composition,
        allow_workspace_shape,
        allow_ingest,
        allow_workflows,
        outcome_registry,
        allow_cognitive,
        require_risk_ack,
        tools_mode,
        payload_mode,
        principal,
        egress,
    };
    if info {
        if hybrid.has_any_flag() {
            eprintln!("error: --hybrid-* flags cannot be combined with --info");
            std::process::exit(2);
        }
        let catalog = tb_mcp::catalog_summary();
        println!(
            "2brain {} (clean-room MIT single binary)",
            env!("CARGO_PKG_VERSION")
        );
        println!("  tools        {}", format_mcp_info_tools_line(&catalog));
        println!(
            "  protocol     MCP 2026-07-28 (stateless) + legacy + SEP-2640 skills + SEP-2663 tasks"
        );
        println!("  transports   stdio (default), streamable-http (--http <ip>:<port>)");
        return;
    }
    let http_cfg = match http {
        Some(bind_addr) => {
            let bearer_token = match resolve_http_token(http_token_file.as_deref()) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("error loading HTTP auth token: {err}");
                    std::process::exit(2);
                }
            };
            let mut cfg = HttpServerConfig::loopback(bind_addr);
            cfg.bearer_token = bearer_token;
            cfg.allowed_hosts = http_allow_hosts;
            cfg.allowed_origins = http_allow_origins;
            cfg.legacy_session_mode = http_legacy_sessions;
            if let Err(err) = cfg.validate() {
                eprintln!("error validating HTTP configuration: {err}");
                std::process::exit(2);
            }
            Some(cfg)
        }
        None => None,
    };
    if let Some(workspace) = in_process {
        run_mcp_in_process(&workspace, policy, http_cfg, audit, &hybrid);
    } else if let Some(target) = socket {
        if hybrid.has_any_flag() {
            eprintln!(
                "error: --hybrid-* flags apply to '2brain daemon start' or '2brain mcp --in-process' (not socket proxy mode)"
            );
            std::process::exit(2);
        }
        let (resolved_sock, task_store) = if target.is_dir() {
            match std::fs::canonicalize(&target) {
                Ok(canonical) => (
                    tb_ipc::socket_path_for(&canonical),
                    Some(Arc::new(FileTaskStore::for_workspace(&canonical))
                        as Arc<dyn TaskStorePort>),
                ),
                Err(err) => {
                    eprintln!("error resolving workspace '{}': {err}", target.display());
                    std::process::exit(2);
                }
            }
        } else {
            if policy.allow_workflows {
                eprintln!(
                    "error: --allow-workflows requires passing a workspace directory (not a raw .sock path) so TaskPacket storage can be opened"
                );
                std::process::exit(2);
            }
            (target, None)
        };
        run_mcp_over_socket(&resolved_sock, policy, http_cfg, audit, task_store);
    } else {
        eprintln!("error: pass <socket-or-workspace> or --in-process <workspace> to '2brain mcp'");
        std::process::exit(2);
    }
}

pub(crate) fn locator_allowed_by_egress(
    egress: Option<&EgressPolicy>,
    loc: &tb_contracts::Locator,
) -> bool {
    match egress {
        Some(pol) => !pol.is_egress_blocked() && !pol.is_repo_revoked(&loc.repo),
        None => true,
    }
}

async fn attach_socket_event_bridge(
    server: &mut TwoBrainMcp,
    sock_for_bridge: PathBuf,
    egress: Option<EgressPolicy>,
    bridge_cancel: tokio_util::sync::CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    if egress.as_ref().is_some_and(EgressPolicy::is_egress_blocked) {
        return None;
    }
    let initial_stream = tb_ipc::connect_resource_event_stream(&sock_for_bridge)
        .await
        .ok()?;
    let resource_hub = ResourceUpdateHub::new();
    *server = server
        .clone()
        .with_remote_resource_updates(resource_hub.clone());
    Some(tb_ipc::spawn_resource_event_bridge_events(
        sock_for_bridge,
        Some(initial_stream),
        bridge_cancel,
        move |ev| match ev {
            tb_ipc::ResourceBridgeEvent::Updated(loc) => {
                if locator_allowed_by_egress(egress.as_ref(), &loc) {
                    resource_hub.notify_locator(&loc);
                }
            }
            tb_ipc::ResourceBridgeEvent::Lagged(_) => {
                resource_hub.notify_lagged();
            }
        },
    ))
}

fn run_mcp_over_socket(
    socket: &std::path::Path,
    policy: LaunchPolicy,
    http_cfg: Option<HttpServerConfig>,
    audit: Option<Arc<dyn AuditRecorder>>,
    task_store: Option<Arc<dyn TaskStorePort>>,
) {
    let client: Arc<dyn AppDispatcher> = Arc::new(
        IpcClient::new(socket.to_path_buf()).with_optional_principal(policy.principal.as_deref()),
    );
    let egress_for_bridge = policy.egress.clone();
    let mut server = match TwoBrainMcp::try_new_with_audit(client, policy, audit) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("mcp init error: {err}");
            std::process::exit(1);
        }
    };
    if let Some(ts) = task_store {
        server = server.with_task_store(ts);
    }
    let runtime = build_mcp_runtime(http_cfg.is_some());
    let sock_for_bridge = socket.to_path_buf();
    let result = runtime.block_on(async move {
        let bridge_cancel = tokio_util::sync::CancellationToken::new();
        let bridge_task = attach_socket_event_bridge(
            &mut server,
            sock_for_bridge,
            egress_for_bridge,
            bridge_cancel.clone(),
        )
        .await;
        let res = match http_cfg {
            Some(cfg) => server.serve_http(cfg).await,
            None => server.serve_stdio().await,
        };
        bridge_cancel.cancel();
        if let Some(task) = bridge_task {
            let _ = task.await;
        }
        res
    });
    if let Err(err) = result {
        eprintln!("mcp server error: {err}");
        std::process::exit(1);
    }
}

struct InProcessMcpRun {
    canonical: PathBuf,
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    server: TwoBrainMcp,
    watcher_cb: Option<LocatorNotifyCallback>,
    hybrid_sweep_ttl: Option<u64>,
    http_cfg: Option<HttpServerConfig>,
}

async fn serve_in_process_mcp(run: InProcessMcpRun) -> Result<(), tb_mcp::McpServerError> {
    let (_watcher, refresh_task) =
        spawn_watcher(run.canonical, Arc::clone(&run.app), run.watcher_cb).map_err(|err| {
            tb_mcp::McpServerError::Transport(format!(
                "failed to start workspace watcher worker: {err}"
            ))
        })?;
    let hybrid_sweep_task = run
        .hybrid_sweep_ttl
        .map(|ttl| spawn_hybrid_idle_sweeper(Arc::clone(&run.app), ttl));
    let res = match run.http_cfg {
        Some(cfg) => run.server.serve_http(cfg).await,
        None => run.server.serve_stdio().await,
    };
    if let Some(task) = hybrid_sweep_task {
        task.abort();
    }
    refresh_task.abort();
    res
}

fn run_mcp_in_process(
    workspace: &std::path::Path,
    policy: LaunchPolicy,
    http_cfg: Option<HttpServerConfig>,
    audit: Option<Arc<dyn AuditRecorder>>,
    hybrid: &HybridCliArgs,
) {
    let prepared_hybrid = match prepare_hybrid_cli_config(hybrid) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let canonical = match std::fs::canonicalize(workspace) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };
    if let Err(err) = tb_journal::recover_outcome_registry(&canonical) {
        eprintln!("error recovering outcome registry: {err}");
        std::process::exit(1);
    }
    let (app, task_store) = init_app_with_stores_or_exit(&canonical);
    let hybrid_sweep_ttl = match apply_prepared_hybrid(&app, prepared_hybrid) {
        Ok(ttl) => ttl,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let egress_blocked = policy
        .egress
        .as_ref()
        .is_some_and(EgressPolicy::is_egress_blocked);
    let resource_hub = (!egress_blocked).then(ResourceUpdateHub::new);
    let last_published = Arc::new(std::sync::Mutex::new(snapshot_digest_cursor(
        &app.snapshot(),
    )));
    let disp: Arc<dyn AppDispatcher> = match resource_hub.as_ref() {
        Some(hub) => Arc::new(EventNotifyingDispatcher::for_hub(
            Arc::clone(&app),
            Arc::clone(&last_published),
            hub.clone(),
        )),
        None => Arc::clone(&app) as Arc<dyn AppDispatcher>,
    };
    let mut server = match TwoBrainMcp::try_new_with_audit(disp, policy, audit) {
        Ok(s) => s.with_task_store(task_store),
        Err(err) => {
            eprintln!("mcp init error: {err}");
            std::process::exit(1);
        }
    };
    let watcher_cb: Option<LocatorNotifyCallback> = if let Some(hub) = resource_hub {
        server = server.with_remote_resource_updates(hub.clone());
        let watch_app = Arc::clone(&app);
        let watch_last = Arc::clone(&last_published);
        let watch_sink = SnapshotEventSink::Hub(hub);
        Some(Arc::new(move |_loc: &tb_contracts::Locator| {
            publish_snapshot_delta(&watch_app, &watch_last, &watch_sink);
        }))
    } else {
        None
    };
    let runtime = build_mcp_runtime(http_cfg.is_some());
    if let Err(err) = runtime.block_on(serve_in_process_mcp(InProcessMcpRun {
        canonical,
        app,
        server,
        watcher_cb,
        hybrid_sweep_ttl,
        http_cfg,
    })) {
        eprintln!("mcp server error: {err}");
        std::process::exit(1);
    }
}

fn log_startup_outcome_compaction(canonical: &std::path::Path) {
    match tb_journal::auto_compact_outcome_registry(canonical) {
        Ok(pruned) => crate::daemon_log::emit_daemon_event(
            "daemon.outcome_compaction",
            serde_json::json!({
                "trigger": "startup",
                "outcome": "ok",
                "pruned": pruned,
                "quota": outcome_quota_fields(canonical),
            }),
        ),
        Err(err) => crate::daemon_log::emit_daemon_event(
            "daemon.outcome_compaction",
            serde_json::json!({ "trigger": "startup", "outcome": "error", "error": err }),
        ),
    }
}

fn finish_runtime_build(
    builder: &mut tokio::runtime::Builder,
    max_blocking: usize,
    label: &str,
) -> tokio::runtime::Runtime {
    builder
        .max_blocking_threads(max_blocking)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
        .unwrap_or_else(|err| {
            eprintln!("error starting {label} runtime: {err}");
            std::process::exit(1);
        })
}

fn build_mcp_runtime(is_http: bool) -> tokio::runtime::Runtime {
    if is_http {
        build_daemon_runtime()
    } else {
        build_stdio_runtime()
    }
}

/// Minimal single-threaded Tokio runtime for sequential `2brain mcp` stdio adapters
/// (`current_thread` + bounded `max_blocking_threads = 4`).
pub(crate) fn build_stdio_runtime() -> tokio::runtime::Runtime {
    let mut b = tokio::runtime::Builder::new_current_thread();
    finish_runtime_build(&mut b, 4, "stdio")
}

/// Bounded Tokio runtime for `2brain daemon start` (`worker_threads = 2`,
/// `max_blocking_threads = 32`, `thread_keep_alive = 10s`).
pub(crate) fn build_daemon_runtime() -> tokio::runtime::Runtime {
    let mut b = tokio::runtime::Builder::new_multi_thread();
    b.worker_threads(2);
    finish_runtime_build(&mut b, 32, "daemon")
}

pub(crate) fn is_mutating_fs_event(kind: &notify::EventKind) -> bool {
    use notify::EventKind;
    use notify::event::{AccessKind, AccessMode, ModifyKind};
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) => true,
        EventKind::Modify(ModifyKind::Metadata(_)) => false,
        EventKind::Modify(_) => true,
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) | EventKind::Any | EventKind::Other => false,
    }
}

fn is_manifest_file_path(path: &std::path::Path) -> bool {
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if fname == "workspace.yaml" {
        return true;
    }
    if matches!(fname, "repo.yaml" | "ignore") {
        return path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some(".2brain");
    }
    false
}

fn is_relevant_watch_path(path: &std::path::Path) -> bool {
    if path.components().any(|c| c.as_os_str() == ".git") {
        return false;
    }
    let lossy = path.to_string_lossy();
    if lossy.contains(".2brain/engine") || lossy.contains(".2brain\\engine") {
        return false;
    }
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    fname.ends_with(".md")
        || fname.ends_with(".type.yaml")
        || is_manifest_file_path(path)
        || path.is_dir()
}

fn is_relevant_watch_path_for_snapshot(
    path: &std::path::Path,
    snap: &tb_app::VaultSnapshot,
) -> bool {
    if !is_relevant_watch_path(path) {
        return false;
    }
    if is_manifest_file_path(path) {
        return true;
    }
    if snap.members.is_empty() {
        return true;
    }
    let mut matched_any_member = false;
    for (repo, meta) in snap.members.iter() {
        let mroot = std::path::Path::new(&meta.root);
        if !path.starts_with(mroot) {
            continue;
        }
        matched_any_member = true;
        let mp = snap.member_paths_for(repo);
        let note_root = mp
            .note_root_prefix()
            .map_or_else(|| mroot.to_path_buf(), |rel| mroot.join(rel));
        if path.starts_with(&note_root) {
            return true;
        }
        let is_scoped_dot2brain = mp.note_root_prefix().is_some() && path == mroot.join(".2brain");
        if is_scoped_dot2brain && path.is_dir() {
            return true;
        }
    }
    !matched_any_member
}

pub(crate) fn diff_changed_locators(
    prev: &tb_app::VaultSnapshot,
    fresh: &tb_app::VaultSnapshot,
) -> Vec<tb_contracts::Locator> {
    let mut changed = Vec::new();
    for (loc, f_new) in &fresh.files {
        match prev.files.get(loc) {
            Some(f_old) if Arc::ptr_eq(f_old, f_new) || f_old.sha256 == f_new.sha256 => {}
            _ => changed.push(loc.clone()),
        }
    }
    for loc in prev.files.keys() {
        if !fresh.files.contains_key(loc) {
            changed.push(loc.clone());
        }
    }
    changed.sort();
    changed
}

fn diff_changed_locators_from_digests(
    prev: &std::collections::BTreeMap<tb_contracts::Locator, tb_contracts::RevisionDigest>,
    fresh: &tb_app::VaultSnapshot,
) -> Vec<tb_contracts::Locator> {
    let mut changed = Vec::new();
    for (loc, f_new) in &fresh.files {
        match prev.get(loc) {
            Some(old_sha) if *old_sha == f_new.sha256 => {}
            _ => changed.push(loc.clone()),
        }
    }
    for loc in prev.keys() {
        if !fresh.files.contains_key(loc) {
            changed.push(loc.clone());
        }
    }
    changed.sort();
    changed
}

type LocatorNotifyCallback = Arc<dyn Fn(&tb_contracts::Locator) + Send + Sync>;

const WATCHER_MUTATION_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const SLOW_COALESCED_WATCHER_MS: u64 = 250;

struct WatcherLogContext {
    force_full: bool,
    did_full: bool,
    search_compacted: bool,
    elapsed_ms: u64,
    mutation_wait_ms: u64,
}

fn watcher_reload_event_details(
    generation: u64,
    changed_count: usize,
    timing: tb_app::SnapshotRefreshTiming,
    ctx: &WatcherLogContext,
) -> serde_json::Value {
    serde_json::json!({
        "generation": generation,
        "changed_count": changed_count,
        "force_full": ctx.force_full,
        "did_full": ctx.did_full,
        "search_compacted": ctx.search_compacted,
        "elapsed_ms": ctx.elapsed_ms,
        "mutation_wait_ms": ctx.mutation_wait_ms,
        "lock_wait_ms": timing.lock_wait_ms,
        "reload_ms": timing.reload_ms,
    })
}

fn watcher_coalesced_event_details(
    timing: tb_app::SnapshotRefreshTiming,
    ctx: &WatcherLogContext,
) -> serde_json::Value {
    serde_json::json!({
        "force_full": ctx.force_full,
        "elapsed_ms": ctx.elapsed_ms,
        "mutation_wait_ms": ctx.mutation_wait_ms,
        "lock_wait_ms": timing.lock_wait_ms,
        "reload_ms": timing.reload_ms,
    })
}

fn log_watcher_reload_success(
    prev: &tb_app::VaultSnapshot,
    fresh: &tb_app::VaultSnapshot,
    timing: tb_app::SnapshotRefreshTiming,
    ctx: &WatcherLogContext,
    worker_cb: Option<&LocatorNotifyCallback>,
) {
    let delta = diff_changed_locators(prev, fresh);
    crate::daemon_log::emit_daemon_event(
        "daemon.watcher.reload",
        watcher_reload_event_details(fresh.generation.0, delta.len(), timing, ctx),
    );
    if let Some(notify_cb) = worker_cb {
        for loc in &delta {
            notify_cb(loc);
        }
    }
}

fn run_watcher_reload_step(
    worker_app: &App<tb_fs_git::FsWorkspaceStore>,
    worker_cb: Option<&LocatorNotifyCallback>,
    changed: &[PathBuf],
    force_full: bool,
) {
    let started = std::time::Instant::now();
    // Wait briefly for any in-flight daemon mutation (`atomic_write` -> `git commit` ->
    // `refresh_after_mutation_for`) so self-originated `inotify` events do not race
    // `refresh_lock` on uncommitted disk state or block `create_file`/`edit_file`.
    let _drained = worker_app.wait_for_in_flight_mutations(WATCHER_MUTATION_WAIT_TIMEOUT);
    let mutation_wait_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut did_full = force_full;
    let mut search_compacted = false;
    let res =
        worker_app.refresh_snapshot_if_changed_optional_timed(force_full, |prev, next_gen| {
            let out = worker_app
                .store()
                .refresh_for_watcher_detailed(prev, changed, force_full, next_gen)?;
            did_full = out.did_full;
            search_compacted = out.search_compacted;
            Ok::<_, tb_fs_git::FsError>(out.snapshot)
        });
    let ctx = WatcherLogContext {
        force_full,
        did_full,
        search_compacted,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        mutation_wait_ms,
    };
    match res {
        Ok((_, _, false, timing)) if ctx.elapsed_ms >= SLOW_COALESCED_WATCHER_MS => {
            crate::daemon_log::emit_daemon_event(
                "daemon.watcher.coalesced",
                watcher_coalesced_event_details(timing, &ctx),
            );
        }
        Ok((_, _, false, _)) => {}
        Ok((prev, fresh, true, timing)) => {
            log_watcher_reload_success(&prev, &fresh, timing, &ctx, worker_cb);
        }
        Err(err) => {
            crate::daemon_log::emit_daemon_event(
                "daemon.watcher.error",
                serde_json::json!({
                    "force_full": ctx.force_full,
                    "did_full": ctx.did_full,
                    "elapsed_ms": ctx.elapsed_ms,
                    "mutation_wait_ms": ctx.mutation_wait_ms,
                    "error": err.to_string(),
                }),
            );
        }
    }
}

pub(crate) fn spawn_watcher(
    watch_root: PathBuf,
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    on_locator_changed: Option<LocatorNotifyCallback>,
) -> Result<
    (
        Option<notify::RecommendedWatcher>,
        tokio::task::JoinHandle<()>,
    ),
    String,
> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<PathBuf>>(64);
    let overflowed = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let overflowed_cb = Arc::clone(&overflowed);
    let wake_cb = Arc::clone(&wake);
    let watch_app = Arc::clone(&app);
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                if !is_mutating_fs_event(&ev.kind) {
                    return;
                }
                let snap = watch_app.snapshot();
                let relevant: Vec<PathBuf> = ev
                    .paths
                    .into_iter()
                    .filter(|p| is_relevant_watch_path_for_snapshot(p, &snap))
                    .collect();
                if !relevant.is_empty() {
                    match tx.try_send(relevant) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            // Record overflow and wake the consumer so a full reload is guaranteed
                            // even if a burst filled the channel mid-scan.
                            overflowed_cb.store(true, Ordering::SeqCst);
                            wake_cb.notify_one();
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
                    }
                }
            }
        }) {
            Ok(w) => Some(w),
            Err(err) => {
                eprintln!("warning: filesystem watcher disabled: {err}");
                None
            }
        };
    if let Some(ref mut w) = watcher
        && let Err(err) = w.watch(&watch_root, RecursiveMode::Recursive)
    {
        eprintln!(
            "warning: filesystem watcher disabled for '{}': {err}",
            watch_root.display()
        );
        watcher = None;
    }
    // Dedicated OS reload worker thread isolated from Tokio's blocking pool so concurrent
    // long-polling `tb_watch` calls can NEVER starve filesystem watcher reloads (Rule #2/#45).
    type ReloadJob = (bool, Vec<PathBuf>, tokio::sync::oneshot::Sender<()>);
    let (reload_tx, reload_rx) = std::sync::mpsc::channel::<ReloadJob>();
    let _worker_root = watch_root.clone();
    let worker_app = Arc::clone(&app);
    let worker_cb = on_locator_changed;
    std::thread::Builder::new()
        .name("2brain-watcher".to_owned())
        .spawn(move || {
            while let Ok((force_full, changed, done_tx)) = reload_rx.recv() {
                run_watcher_reload_step(&worker_app, worker_cb.as_ref(), &changed, force_full);
                let _ = done_tx.send(());
            }
        })
        .map_err(|err| format!("failed to spawn 2brain-watcher thread: {err}"))?;

    let task = tokio::spawn(async move {
        loop {
            let mut changed: Vec<PathBuf> = tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(paths) => paths,
                    None => break,
                },
                () = wake.notified() => Vec::new(),
            };
            tokio::time::sleep(Duration::from_millis(60)).await;
            while let Ok(more) = rx.try_recv() {
                changed.extend(more);
            }
            // Clear overflow BEFORE scanning so any concurrent overflow arriving during the
            // scan sets the flag again and re-notifies `wake` for a follow-up full pass.
            let force_full = overflowed.swap(false, Ordering::SeqCst);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            if reload_tx.send((force_full, changed, done_tx)).is_err() {
                break;
            }
            let _ = done_rx.await;
        }
    });
    Ok((watcher, task))
}

#[cfg(test)]
mod watcher_log_tests {
    use super::*;

    #[test]
    fn wave55_watcher_reload_and_coalesced_events_carry_stage_timings() {
        let timing = tb_app::SnapshotRefreshTiming {
            lock_wait_ms: 4,
            reload_ms: 21,
        };
        let ctx = WatcherLogContext {
            force_full: false,
            did_full: false,
            search_compacted: true,
            elapsed_ms: 27,
            mutation_wait_ms: 2,
        };

        let reload_line = crate::daemon_log::format_daemon_event(
            "daemon.watcher.reload",
            watcher_reload_event_details(9, 1, timing, &ctx),
        );
        let reload: serde_json::Value =
            serde_json::from_str(&reload_line).expect("valid reload JSONL");
        assert_eq!(reload["schema"], "2brain.log/v1");
        assert_eq!(reload["component"], "daemon");
        assert_eq!(reload["event"], "daemon.watcher.reload");
        assert_eq!(reload["generation"], 9);
        assert_eq!(reload["changed_count"], 1);
        assert_eq!(reload["did_full"], false);
        assert_eq!(reload["search_compacted"], true);
        assert_eq!(reload["mutation_wait_ms"], 2);
        assert_eq!(reload["lock_wait_ms"], 4);
        assert_eq!(reload["reload_ms"], 21);
        assert_eq!(reload["elapsed_ms"], 27);

        let coalesced_line = crate::daemon_log::format_daemon_event(
            "daemon.watcher.coalesced",
            watcher_coalesced_event_details(timing, &ctx),
        );
        let coalesced: serde_json::Value =
            serde_json::from_str(&coalesced_line).expect("valid coalesced JSONL");
        assert_eq!(coalesced["schema"], "2brain.log/v1");
        assert_eq!(coalesced["event"], "daemon.watcher.coalesced");
        assert_eq!(coalesced["force_full"], false);
        assert_eq!(coalesced["mutation_wait_ms"], 2);
        assert_eq!(coalesced["lock_wait_ms"], 4);
        assert_eq!(coalesced["reload_ms"], 21);
        assert_eq!(coalesced["elapsed_ms"], 27);
    }
}
