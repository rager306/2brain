//! Subcommand `2brain garden bench-judges` (`2brain.garden-bench-judges/v1`):
//! Head-to-head calibrated evaluation and multimodal smoke probe across decision judges.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
use serde::Deserialize;
use serde_json::{Value, json};
use tb_app::llm_port::{
    DecisionChoice, DecisionOutcome, DecisionQuestion, DecisionRequest, MediaBlock, MediaKind,
    MediaSource, PayloadClass,
};
use tb_gardener::{DlpPolicy, DlpRoute, ProviderRef};
use tb_llm::{GeminiDecisionsClient, HttpClient, OpenAiClient, SystemOneClient};

use super::bench_metrics::{
    JudgeBenchReport, NoteEvalSample, compute_agreement_gate, summarize_judge,
};
use super::providers::{ResolvedEndpoint, ResolvedProvider, resolve_provider_ref};
use crate::cmd_daemon::{MAX_CLI_JSON_BYTES, read_regular_file_to_string_nofollow};
use crate::enrich::write_file_atomic_nofollow;

const NOTE_TYPES: [&str; 9] = [
    "claim",
    "decision",
    "error",
    "extract",
    "insight",
    "manual",
    "moc",
    "pattern",
    "principle",
];

const STALE_INSTRUCTIONS: &str = "The NOTE is one vault note: a DESCRIPTION and a BODY_EXCERPT. \
Decide whether the description still describes the body. Say true only if the description's \
substantive claims are supported by the body. Say false if it names a different subject, \
contradicts the body, or asserts a scope, status or count the body does not contain. \
The CANDIDATE is irrelevant here.";

const TYPE_INSTRUCTIONS: &str = "Which single note type does the NOTE's BODY_EXCERPT belong to? \
Choose by the role the text plays, not by its folder: claim (one asserted proposition), \
decision (a chosen option with rationale), error (a failure mode and its correction), \
extract (a source extraction), insight (a conclusion drawn from evidence), \
manual (user documentation), moc (a map of links), pattern (reusable implementation rules), \
principle (a general design rule).";

const DUPLICATE_INSTRUCTIONS: &str = "Is the NOTE the same claim as the CANDIDATE? \
Answer true only if both assert the same proposition (same mechanism, number, decision or conclusion), \
not merely the same topic.";

pub(super) struct BenchArgs {
    pub(super) labels: PathBuf,
    pub(super) judges: Vec<String>,
    pub(super) threshold: f64,
    pub(super) concurrency: usize,
    pub(super) limit: Option<usize>,
    pub(super) media_smoke: Option<PathBuf>,
    pub(super) allow_multimodal_cloud_egress: bool,
    pub(super) out: Option<PathBuf>,
    pub(super) as_json: bool,
}

#[derive(Clone, Deserialize)]
struct LabelFile {
    notes: Vec<LabelNote>,
}

#[derive(Clone, Deserialize)]
struct LabelNote {
    path: String,
    #[serde(rename = "type")]
    note_type: String,
    description: String,
    excerpt: String,
    labels: NoteLabels,
    duplicate_candidate: DuplicateCandidate,
}

#[derive(Clone, Deserialize)]
struct NoteLabels {
    stale_description: BoolLabel,
    #[serde(rename = "type")]
    type_label: StrLabel,
    duplicate_of: DuplicateOfLabel,
}

#[derive(Clone, Deserialize)]
struct BoolLabel {
    value: String,
}

#[derive(Clone, Deserialize)]
struct StrLabel {
    value: String,
}

#[derive(Clone, Deserialize)]
struct DuplicateOfLabel {
    value: Option<String>,
}

#[derive(Clone, Deserialize)]
struct DuplicateCandidate {
    description: String,
    excerpt: String,
}

struct OwnedDispatchClients {
    openai: OpenAiClient,
    systemone: SystemOneClient,
    gemini: GeminiDecisionsClient,
}

pub(super) fn run_bench_judges(args: BenchArgs) {
    validate_bench_args(&args);
    let notes = load_bench_notes(&args.labels, args.limit);
    let media_block = args
        .media_smoke
        .as_deref()
        .map(|p| load_validated_media(p, args.allow_multimodal_cloud_egress));
    let providers = resolve_all_bench_providers(&args.judges);

    let (reports, agreement) = execute_bench_suite(
        &providers,
        &notes,
        media_block.as_ref(),
        (args.concurrency, args.threshold),
    );
    emit_bench_output(&args, &notes, &reports, &agreement);
}

fn validate_bench_args(args: &BenchArgs) {
    if !args.threshold.is_finite() || !(0.5..=1.0).contains(&args.threshold) {
        eprintln!("error: --threshold must be within [0.5, 1.0]");
        std::process::exit(2);
    }
    if args.concurrency == 0 || args.judges.is_empty() {
        eprintln!("error: provide >=1 --judge and positive --concurrency");
        std::process::exit(2);
    }
    if args.limit == Some(0) {
        eprintln!("error: --limit must be >= 1");
        std::process::exit(2);
    }
}

fn load_bench_notes(path: &Path, limit: Option<usize>) -> Vec<LabelNote> {
    let raw = read_regular_file_to_string_nofollow(path, MAX_CLI_JSON_BYTES, "labels fixture")
        .unwrap_or_else(|e| {
            eprintln!("error: {e}");
            std::process::exit(2);
        });
    let parsed: LabelFile = serde_json::from_str(&raw).unwrap_or_else(|e| {
        eprintln!("error parsing labels fixture '{}': {e}", path.display());
        std::process::exit(2);
    });
    let notes: Vec<LabelNote> = match limit {
        Some(n) => parsed.notes.into_iter().take(n).collect(),
        None => parsed.notes,
    };
    if notes.is_empty() {
        eprintln!("error: labels fixture has 0 notes");
        std::process::exit(2);
    }
    notes
}

fn resolve_all_bench_providers(specs: &[String]) -> Vec<(String, ResolvedProvider)> {
    specs
        .iter()
        .map(|s| {
            let p = resolve_bench_provider(s).unwrap_or_else(|e| {
                eprintln!("error resolving --judge '{s}': {e}");
                std::process::exit(2);
            });
            (s.clone(), p)
        })
        .collect()
}

fn execute_bench_suite(
    providers: &[(String, ResolvedProvider)],
    notes: &[LabelNote],
    media_block: Option<&MediaBlock>,
    (concurrency, threshold): (usize, f64),
) -> (Vec<JudgeBenchReport>, Value) {
    let http = HttpClient::new().unwrap_or_else(|e| {
        eprintln!("error creating HTTP client: {e}");
        std::process::exit(1);
    });
    let dispatch = Arc::new(OwnedDispatchClients {
        openai: OpenAiClient::new(http.clone()),
        systemone: SystemOneClient::new(http.clone()),
        gemini: GeminiDecisionsClient::new(http),
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(concurrency.clamp(1, 4))
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!("error creating tokio runtime: {e}");
            std::process::exit(1);
        });

    let mut per_judge_samples = Vec::with_capacity(providers.len());
    let mut reports = Vec::with_capacity(providers.len());
    for (spec, prov) in providers {
        let samples = rt.block_on(eval_one_judge(
            Arc::clone(&dispatch),
            prov.clone(),
            notes,
            concurrency,
        ));
        let media_res = media_block.map(|mb| rt.block_on(run_media_smoke(&dispatch, prov, mb)));
        let report = summarize_judge(spec, prov, &samples, (threshold, media_res));
        per_judge_samples.push((spec.clone(), samples));
        reports.push(report);
    }
    let agreement = compute_agreement_gate(&per_judge_samples, threshold);
    (reports, agreement)
}

fn emit_bench_output(
    args: &BenchArgs,
    notes: &[LabelNote],
    reports: &[JudgeBenchReport],
    agreement: &Value,
) {
    let payload = json!({
        "schema_version": "2brain.garden-bench-judges/v1",
        "labels": args.labels.display().to_string(),
        "notes_count": notes.len(),
        "threshold": args.threshold,
        "judges": reports,
        "agreement_gate": agreement,
    });
    let pretty = serde_json::to_string_pretty(&payload).expect("json serialization");
    if let Some(out_path) = args.out.as_deref()
        && let Err(e) = write_file_atomic_nofollow(out_path, format!("{pretty}\n").as_bytes())
    {
        eprintln!("error writing '{}': {e}", out_path.display());
        std::process::exit(1);
    }
    if args.as_json {
        println!("{pretty}");
        return;
    }
    println!(
        "2brain garden bench-judges notes={} threshold={:.2}",
        notes.len(),
        args.threshold
    );
    for r in reports {
        print_judge_row(r);
    }
}

fn print_judge_row(r: &JudgeBenchReport) {
    let dup = &r.tasks["duplicate"];
    let stale = &r.tasks["stale_description"];
    let typ = &r.tasks["type"];
    println!(
        "  {} ({}) err={} tok={} cost=${:.6} p50={:.1}ms p95={:.1}ms | dup(P={:.3},R={:.3},κ={:.3}) stale(R={:.3},ece={:.3}) type(acc={:.3})",
        r.spec,
        r.model,
        r.errors,
        r.total_input_tokens,
        r.estimated_cost_usd,
        r.latency_ms_p50,
        r.latency_ms_p95,
        dup.yes_precision.unwrap_or(0.0),
        dup.yes_recall.unwrap_or(0.0),
        dup.cohens_kappa.unwrap_or(0.0),
        stale.yes_recall.unwrap_or(0.0),
        stale.ece_overall.unwrap_or(0.0),
        typ.accuracy.unwrap_or(0.0),
    );
}

fn resolve_bench_provider(spec: &str) -> Result<ResolvedProvider, String> {
    let parts: Vec<&str> = spec.splitn(3, ':').collect();
    if parts.len() < 2 {
        return Err(format!(
            "invalid --judge spec '{spec}' (expected <provider>:<model>[:<endpoint_url>])"
        ));
    }
    let kind = parts[0].trim().to_ascii_lowercase();
    let model = parts[1].trim().to_owned();
    if kind.is_empty() || model.is_empty() {
        return Err(format!(
            "invalid --judge spec '{spec}' (empty provider or model)"
        ));
    }
    let url_override = parts.get(2).copied().filter(|s| !s.trim().is_empty());
    let (in_price, out_price) = default_judge_pricing(&model);
    let pref = ProviderRef {
        kind: kind.clone(),
        endpoint_ref: kind,
        model,
        api_key_env: None,
        input_price_per_mtok: in_price,
        output_price_per_mtok: out_price,
    };
    resolve_provider_ref(&pref, false, url_override, None)
}

fn default_judge_pricing(model: &str) -> (Option<f64>, Option<f64>) {
    match model.to_ascii_lowercase().as_str() {
        "subq-snap-1.3" | "subq-snap-latest" => (Some(0.04), Some(0.0)),
        "gemini-decision-1" | "gpt-6-luna" => (Some(0.10), Some(0.0)),
        "d1" | "liquid-d1" => (Some(0.02), Some(0.0)),
        _ => (None, None),
    }
}

fn infer_media_mime_and_kind(path: &Path) -> (&'static str, MediaKind) {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => ("image/png", MediaKind::Image),
        Some("jpg" | "jpeg") => ("image/jpeg", MediaKind::Image),
        Some("webp") => ("image/webp", MediaKind::Image),
        Some("pdf") => ("application/pdf", MediaKind::Document),
        Some("wav") => ("audio/wav", MediaKind::Audio),
        Some("mp3") => ("audio/mpeg", MediaKind::Audio),
        Some("mp4") => ("video/mp4", MediaKind::Video),
        _ => ("application/octet-stream", MediaKind::Document),
    }
}

fn load_validated_media(path: &Path, allow_cloud: bool) -> MediaBlock {
    let dlp = DlpPolicy {
        allow_multimodal_cloud_egress: allow_cloud,
        ..DlpPolicy::default()
    };
    let (mime, kind) = infer_media_mime_and_kind(path);
    // Preflight policy & MIME before touching disk so blocked runs never allocate media RAM.
    if let Err(reason) = dlp.admit_media(DlpRoute::CloudEligible, mime, 1) {
        eprintln!(
            "error: multimodal DLP policy refused '{}': {reason}",
            path.display()
        );
        std::process::exit(2);
    }
    let data = read_confined_media_bytes(path, &dlp, mime);
    MediaBlock {
        kind,
        source: MediaSource::InlineBytes {
            mime_type: mime.to_owned(),
            data,
        },
        resolution: None,
    }
}

fn read_confined_media_bytes(path: &Path, dlp: &DlpPolicy, mime: &str) -> Vec<u8> {
    let fd = openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .unwrap_or_else(|e| {
        eprintln!("error opening media '{}': {e}", path.display());
        std::process::exit(2);
    });
    let st = fstat(&fd).unwrap_or_else(|e| {
        eprintln!("error stating media '{}': {e}", path.display());
        std::process::exit(2);
    });
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        eprintln!("error: media '{}' is not a regular file", path.display());
        std::process::exit(2);
    }
    let declared_size = usize::try_from(st.st_size).unwrap_or(usize::MAX);
    if declared_size > dlp.max_media_bytes {
        eprintln!(
            "error: media '{}' exceeds max_media_bytes ({declared_size} > {})",
            path.display(),
            dlp.max_media_bytes
        );
        std::process::exit(2);
    }
    let mut data = Vec::new();
    std::fs::File::from(fd)
        .take((dlp.max_media_bytes as u64) + 1)
        .read_to_end(&mut data)
        .unwrap_or_else(|e| {
            eprintln!("error reading media '{}': {e}", path.display());
            std::process::exit(2);
        });
    if let Err(reason) = dlp.admit_media(DlpRoute::CloudEligible, mime, data.len()) {
        eprintln!(
            "error: multimodal DLP policy refused '{}': {reason}",
            path.display()
        );
        std::process::exit(2);
    }
    data
}

fn bench_questions() -> Vec<DecisionQuestion> {
    vec![
        DecisionQuestion::Predicate {
            name: "stale_description".to_owned(),
            instructions: STALE_INSTRUCTIONS.to_owned(),
        },
        DecisionQuestion::Choice {
            name: "type".to_owned(),
            instructions: TYPE_INSTRUCTIONS.to_owned(),
            choices: NOTE_TYPES
                .iter()
                .map(|t| DecisionChoice {
                    value: (*t).to_owned(),
                    description: String::new(),
                })
                .collect(),
        },
        DecisionQuestion::Predicate {
            name: "duplicate".to_owned(),
            instructions: DUPLICATE_INSTRUCTIONS.to_owned(),
        },
    ]
}

fn format_bench_input(note: &LabelNote) -> String {
    json!({
        "NOTE": {
            "declared_type": note.note_type,
            "description": note.description,
            "body_excerpt": note.excerpt,
        },
        "CANDIDATE": {
            "description": note.duplicate_candidate.description,
            "body_excerpt": note.duplicate_candidate.excerpt,
        }
    })
    .to_string()
}

async fn dispatch_owned_decision(
    clients: &OwnedDispatchClients,
    provider: &ResolvedProvider,
    req: &DecisionRequest,
) -> Result<DecisionOutcome, tb_app::llm_port::LlmError> {
    let sec = provider.secret.as_ref();
    let kind_lower = provider.kind.to_ascii_lowercase();
    match (kind_lower.as_str(), &provider.endpoint) {
        ("subq" | "systemone" | "liquid" | "openrouter", ResolvedEndpoint::Cloud(ep)) => {
            clients.systemone.systemone(ep, sec, req).await
        }
        ("subq" | "systemone" | "liquid" | "openrouter", ResolvedEndpoint::Loopback(ep)) => {
            clients.systemone.systemone(ep, sec, req).await
        }
        ("gemini" | "gemini-decisions" | "google", ResolvedEndpoint::Cloud(ep)) => {
            clients.gemini.decisions(ep, sec, req).await
        }
        ("gemini" | "gemini-decisions" | "google", ResolvedEndpoint::Loopback(ep)) => {
            clients.gemini.decisions(ep, sec, req).await
        }
        (_, ResolvedEndpoint::Cloud(ep)) => clients.openai.decisions(ep, sec, req).await,
        (_, ResolvedEndpoint::Loopback(ep)) => clients.openai.decisions(ep, sec, req).await,
    }
}

async fn eval_one_judge(
    clients: Arc<OwnedDispatchClients>,
    provider: ResolvedProvider,
    notes: &[LabelNote],
    concurrency: usize,
) -> Vec<NoteEvalSample> {
    let sem = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let provider = Arc::new(provider);
    let qs = Arc::new(bench_questions());
    let mut join_set = tokio::task::JoinSet::new();

    for (idx, note) in notes.iter().enumerate() {
        let sem_c = Arc::clone(&sem);
        let clients_c = Arc::clone(&clients);
        let prov_c = Arc::clone(&provider);
        let qs_c = Arc::clone(&qs);
        let note_c = note.clone();
        join_set.spawn(async move {
            let _permit = sem_c.acquire_owned().await.expect("sem");
            let req = DecisionRequest {
                model: prov_c.model.clone(),
                input: format_bench_input(&note_c),
                questions: (*qs_c).clone(),
                media: Vec::new(),
                payload: PayloadClass::CloudEligible,
            };
            let t0 = Instant::now();
            let res = dispatch_owned_decision(&clients_c, &prov_c, &req).await;
            let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
            (idx, build_sample(&note_c, res, latency_ms))
        });
    }

    collect_joined_samples(&mut join_set, notes).await
}

async fn collect_joined_samples(
    join_set: &mut tokio::task::JoinSet<(usize, NoteEvalSample)>,
    notes: &[LabelNote],
) -> Vec<NoteEvalSample> {
    let mut by_idx: BTreeMap<usize, NoteEvalSample> = BTreeMap::new();
    let mut join_failures = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((idx, sample)) => {
                by_idx.insert(idx, sample);
            }
            Err(err) => join_failures.push(format!("worker_panic: {err}")),
        }
    }
    notes
        .iter()
        .enumerate()
        .map(|(idx, note)| {
            by_idx.remove(&idx).unwrap_or_else(|| {
                let msg = join_failures
                    .pop()
                    .unwrap_or_else(|| "worker_task_missing_sample".to_owned());
                failed_sample(note, 0.0, msg)
            })
        })
        .collect()
}

fn failed_sample(note: &LabelNote, latency_ms: f64, msg: String) -> NoteEvalSample {
    NoteEvalSample {
        path: note.path.clone(),
        gold_stale: note
            .labels
            .stale_description
            .value
            .eq_ignore_ascii_case("yes"),
        gold_type: note.labels.type_label.value.clone(),
        gold_dup: note.labels.duplicate_of.value.is_some(),
        stale_prob: None,
        type_choice: None,
        dup_prob: None,
        latency_ms,
        input_tokens: 0,
        failed: true,
        error_msg: Some(msg),
    }
}

fn build_sample(
    note: &LabelNote,
    res: Result<DecisionOutcome, tb_app::llm_port::LlmError>,
    latency_ms: f64,
) -> NoteEvalSample {
    match res {
        Ok(outcome) => {
            let stale_acc_p = outcome
                .predicates
                .iter()
                .find(|p| p.name == "stale_description")
                .map(|p| p.probability);
            let dup_prob = outcome
                .predicates
                .iter()
                .find(|p| p.name == "duplicate")
                .map(|p| p.probability);
            let type_choice = outcome
                .choices
                .iter()
                .find(|c| c.name == "type")
                .map(|c| c.choice.clone());
            NoteEvalSample {
                path: note.path.clone(),
                gold_stale: note
                    .labels
                    .stale_description
                    .value
                    .eq_ignore_ascii_case("yes"),
                gold_type: note.labels.type_label.value.clone(),
                gold_dup: note.labels.duplicate_of.value.is_some(),
                stale_prob: stale_acc_p.map(|p| (1.0 - p).clamp(0.0, 1.0)),
                type_choice,
                dup_prob,
                latency_ms,
                input_tokens: outcome.usage.input_tokens,
                failed: false,
                error_msg: None,
            }
        }
        Err(err) => failed_sample(note, latency_ms, err.to_string()),
    }
}

async fn run_media_smoke(
    clients: &OwnedDispatchClients,
    provider: &ResolvedProvider,
    media: &MediaBlock,
) -> Value {
    let req = DecisionRequest {
        model: provider.model.clone(),
        input: "Evaluate the attached document/image.".to_owned(),
        questions: vec![DecisionQuestion::Predicate {
            name: "attachment_legible".to_owned(),
            instructions: "Does the attached media contain legible content?".to_owned(),
        }],
        media: vec![media.clone()],
        payload: PayloadClass::CloudEligible,
    };
    let t0 = Instant::now();
    match dispatch_owned_decision(clients, provider, &req).await {
        Ok(out) => json!({
            "status": "ok",
            "latency_ms": t0.elapsed().as_secs_f64() * 1000.0,
            "probability": out.predicates.first().map(|p| p.probability),
            "confidence": out.predicates.first().and_then(|p| p.confidence),
            "input_tokens": out.usage.input_tokens,
            "modality_usage": out.modality_usage,
        }),
        Err(err) => json!({
            "status": "error",
            "latency_ms": t0.elapsed().as_secs_f64() * 1000.0,
            "error": err.to_string(),
        }),
    }
}
