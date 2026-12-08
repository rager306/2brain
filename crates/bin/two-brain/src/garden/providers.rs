//! Provider resolution, egress payload wrappers, Stage C question building, and HTTP client bridges.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use tb_gardener::{DecisionQuestionKind, GardenerPolicy, PredicateExpr, ProviderRef};
use tb_llm::{
    AnthropicClient, CloudEndpoint, GeminiDecisionsClient, LoopbackEndpoint, OpenAiClient,
    RedactedSecret, SystemOneClient, decision_request_cloud, decision_request_local,
    generation_request_cloud, generation_request_local,
};

#[derive(Clone)]
pub(super) enum ResolvedEndpoint {
    Cloud(CloudEndpoint),
    Loopback(LoopbackEndpoint),
}

impl ResolvedEndpoint {
    pub(super) fn is_loopback(&self) -> bool {
        matches!(self, Self::Loopback(_))
    }
}

#[derive(Clone)]
pub(super) struct ResolvedProvider {
    pub(super) kind: String,
    pub(super) model: String,
    pub(super) endpoint: ResolvedEndpoint,
    pub(super) secret: Option<RedactedSecret>,
    pub(super) input_price_per_mtok: Option<f64>,
    pub(super) output_price_per_mtok: Option<f64>,
}

impl ResolvedProvider {
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts fit f64 cleanly for USD spend tracking"
    )]
    pub(super) fn estimate_cost_usd(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        let in_usd = self
            .input_price_per_mtok
            .map_or(0.0, |rate| (input_tokens as f64 / 1_000_000.0) * rate);
        let out_usd = self
            .output_price_per_mtok
            .map_or(0.0, |rate| (output_tokens as f64 / 1_000_000.0) * rate);
        in_usd + out_usd
    }
}

pub(super) struct IntakeProviders {
    pub(super) local: Option<ResolvedProvider>,
    pub(super) cloud: Option<ResolvedProvider>,
    pub(super) judge: Option<ResolvedProvider>,
    pub(super) judge_secondary: Option<ResolvedProvider>,
}

pub(super) struct ProviderClients<'a> {
    pub(super) openai: &'a OpenAiClient,
    pub(super) anthropic: &'a AnthropicClient,
    pub(super) systemone: &'a SystemOneClient,
    pub(super) gemini: &'a GeminiDecisionsClient,
    pub(super) rt: &'a tokio::runtime::Runtime,
}

pub(super) enum EgressPayloadRef<'a> {
    Cloud(&'a tb_gardener::CloudPayload),
    Local(&'a tb_gardener::LocalPayload),
}

impl<'a> EgressPayloadRef<'a> {
    pub(super) fn path(&self) -> &'a str {
        match self {
            Self::Cloud(p) => p.path(),
            Self::Local(p) => p.path(),
        }
    }

    pub(super) fn note_hash(&self) -> &'a str {
        match self {
            Self::Cloud(p) => p.note_hash(),
            Self::Local(p) => p.note_hash(),
        }
    }

    pub(super) fn frontmatter_raw(&self) -> &'a str {
        match self {
            Self::Cloud(p) => p.frontmatter_raw(),
            Self::Local(p) => p.frontmatter_raw(),
        }
    }

    pub(super) fn body(&self) -> &'a str {
        match self {
            Self::Cloud(p) => p.body(),
            Self::Local(p) => p.body(),
        }
    }
}

pub(super) fn resolve_intake_providers(
    policy: &GardenerPolicy,
    local_override: Option<&str>,
    cloud_override: Option<&str>,
    (api_key_file, need_cloud_gen): (Option<&Path>, bool),
) -> IntakeProviders {
    let local = match (&policy.providers.local, local_override) {
        (Some(pref), ov) => Some(resolve_role_provider(
            pref,
            (true, ov, api_key_file, "local"),
        )),
        (None, Some(url)) => Some(default_local_override(url)),
        (None, None) => None,
    };
    let cloud = if need_cloud_gen {
        match (&policy.providers.cloud, cloud_override) {
            (Some(pref), ov) => Some(resolve_role_provider(
                pref,
                (false, ov, api_key_file, "cloud"),
            )),
            (None, Some(url)) => Some(default_cloud_override(url, api_key_file)),
            (None, None) => None,
        }
    } else {
        None
    };
    let judge = policy
        .providers
        .judge
        .as_ref()
        .map(|pref| resolve_role_provider(pref, (false, None, api_key_file, "judge")));
    let judge_secondary =
        policy.providers.judge_secondary.as_ref().map(|pref| {
            resolve_role_provider(pref, (false, None, api_key_file, "judge_secondary"))
        });
    IntakeProviders {
        local,
        cloud,
        judge,
        judge_secondary,
    }
}

fn resolve_role_provider(
    pref: &ProviderRef,
    (force_loopback, url_override, api_key_file, role): (bool, Option<&str>, Option<&Path>, &str),
) -> ResolvedProvider {
    resolve_provider_ref(pref, force_loopback, url_override, api_key_file).unwrap_or_else(|err| {
        eprintln!("error configuring {role} provider: {err}");
        std::process::exit(2);
    })
}

fn default_local_override(url: &str) -> ResolvedProvider {
    let ep = LoopbackEndpoint::parse(url).unwrap_or_else(|err| {
        eprintln!("error: invalid --local-endpoint: {err}");
        std::process::exit(2);
    });
    ResolvedProvider {
        kind: "openai-compatible".to_owned(),
        model: "local-default".to_owned(),
        endpoint: ResolvedEndpoint::Loopback(ep),
        secret: None,
        input_price_per_mtok: None,
        output_price_per_mtok: None,
    }
}

fn default_cloud_override(url: &str, api_key_file: Option<&Path>) -> ResolvedProvider {
    let ep = CloudEndpoint::parse(url).unwrap_or_else(|err| {
        eprintln!("error: invalid --cloud-endpoint: {err}");
        std::process::exit(2);
    });
    let secret = resolve_secret(api_key_file, None, "openai", true).unwrap_or_else(|err| {
        eprintln!("error: {err}");
        std::process::exit(2);
    });
    ResolvedProvider {
        kind: "openai".to_owned(),
        model: "gpt-5-mini".to_owned(),
        endpoint: ResolvedEndpoint::Cloud(ep),
        secret,
        input_price_per_mtok: None,
        output_price_per_mtok: None,
    }
}

fn upper_snake(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn is_env_ident(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn resolve_endpoint_url(endpoint_ref: &str) -> Result<String, String> {
    let key = upper_snake(endpoint_ref);
    for env_name in [
        format!("TWOBRAIN_GARDENER_ENDPOINT_{key}"),
        format!("TWOBRAIN_ENDPOINT_{key}"),
    ] {
        if let Some(val) = env_nonempty(&env_name) {
            return Ok(val);
        }
    }
    if is_env_ident(endpoint_ref)
        && let Some(val) = env_nonempty(endpoint_ref)
    {
        return Ok(val);
    }
    well_known_endpoint_url(endpoint_ref).ok_or_else(|| {
        format!(
            "cannot resolve symbolic endpoint_ref '{endpoint_ref}' (set TWOBRAIN_ENDPOINT_{key} or pass --local-endpoint / --cloud-endpoint)"
        )
    })
}

fn well_known_endpoint_url(endpoint_ref: &str) -> Option<String> {
    let url = match endpoint_ref.to_ascii_lowercase().as_str() {
        "openai" | "openai_default" => "https://api.openai.com",
        "anthropic" | "anthropic_default" => "https://api.anthropic.com",
        "subq" | "subq_default" => "https://api.subq.ai",
        "gemini" | "google" | "gemini_decisions" | "gemini-decisions" => {
            "https://generativelanguage.googleapis.com"
        }
        "liquid" | "liquid_d1" => "https://api.liquid.ai",
        "openrouter" | "openrouter_default" => "https://openrouter.ai/api",
        "ollama" | "ollama_local" => "http://127.0.0.1:11434",
        "llama_cpp" | "llama-cpp" | "llama_server" | "llama-server" | "jev" | "d1_local" => {
            "http://127.0.0.1:8080"
        }
        "vllm" => "http://127.0.0.1:8000",
        _ => return None,
    };
    Some(url.to_owned())
}

fn default_env_for_kind(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "anthropic" => "ANTHROPIC_API_KEY",
        "subq" | "systemone" => "SUBQ_API_KEY",
        "gemini" | "gemini-decisions" | "google" => "GEMINI_API_KEY",
        "liquid" => "LIQUID_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        _ => "OPENAI_API_KEY",
    }
}

fn resolve_secret(
    api_key_file: Option<&Path>,
    api_key_env: Option<&str>,
    kind: &str,
    required: bool,
) -> Result<Option<RedactedSecret>, String> {
    if let Some(path) = api_key_file {
        return RedactedSecret::from_file_nofollow(path)
            .map(Some)
            .map_err(|e| format!("invalid --api-key-file '{}': {e}", path.display()));
    }
    if let Some(env_name) = api_key_env {
        return match std::env::var(env_name) {
            Ok(raw) => RedactedSecret::new(raw.trim())
                .map(Some)
                .map_err(|e| format!("invalid secret in env {env_name}: {e}")),
            Err(_) if required => Err(format!(
                "missing required API key env var '{env_name}' (or pass --api-key-file)"
            )),
            Err(_) => Ok(None),
        };
    }
    let fallback_env = default_env_for_kind(kind);
    if let Some(raw) = env_nonempty(fallback_env) {
        return RedactedSecret::new(&raw)
            .map(Some)
            .map_err(|e| format!("invalid secret in env {fallback_env}: {e}"));
    }
    if required {
        Err(format!(
            "cloud endpoint requires an API key via --api-key-file or {fallback_env}"
        ))
    } else {
        Ok(None)
    }
}

pub(super) fn resolve_provider_ref(
    pref: &ProviderRef,
    force_loopback: bool,
    url_override: Option<&str>,
    api_key_file: Option<&Path>,
) -> Result<ResolvedProvider, String> {
    let url = match url_override {
        Some(u) => u.trim().to_owned(),
        None => resolve_endpoint_url(&pref.endpoint_ref)?,
    };
    let endpoint = if force_loopback {
        ResolvedEndpoint::Loopback(
            LoopbackEndpoint::parse(&url).map_err(|e| format!("invalid loopback endpoint: {e}"))?,
        )
    } else if url.starts_with("http://") {
        ResolvedEndpoint::Loopback(
            LoopbackEndpoint::parse(&url).map_err(|e| {
                format!("plain http:// is only allowed for loopback endpoints: {e}")
            })?,
        )
    } else {
        ResolvedEndpoint::Cloud(
            CloudEndpoint::parse(&url).map_err(|e| format!("invalid cloud endpoint: {e}"))?,
        )
    };
    let secret = resolve_secret(
        api_key_file,
        pref.api_key_env.as_deref(),
        &pref.kind,
        !endpoint.is_loopback(),
    )?;
    Ok(ResolvedProvider {
        kind: pref.kind.clone(),
        model: pref.model.clone(),
        endpoint,
        secret,
        input_price_per_mtok: pref.input_price_per_mtok,
        output_price_per_mtok: pref.output_price_per_mtok,
    })
}

struct JudgeQuestionSets {
    predicates: BTreeSet<String>,
    scores: BTreeSet<String>,
    choices: BTreeMap<String, BTreeSet<String>>,
    need_default_predicate: bool,
}

fn collect_judge_questions(expr: &PredicateExpr, sets: &mut JudgeQuestionSets) {
    match expr {
        PredicateExpr::AllPredicatesGte(_) => sets.need_default_predicate = true,
        PredicateExpr::PredicateGte { key, .. }
        | PredicateExpr::PredicateLte { key, .. }
        | PredicateExpr::ConfidenceGte { key, .. } => {
            sets.predicates.insert(key.clone());
        }
        PredicateExpr::ScoreGte { key, .. } | PredicateExpr::ScoreLte { key, .. } => {
            sets.scores.insert(key.clone());
        }
        PredicateExpr::ChoiceIn { key, allowed } => {
            let entry = sets.choices.entry(key.clone()).or_default();
            for opt in allowed {
                entry.insert(opt.clone());
            }
        }
        PredicateExpr::LocalValid => {}
        PredicateExpr::And(items) | PredicateExpr::Or(items) => {
            for item in items {
                collect_judge_questions(item, sets);
            }
        }
    }
}

pub(super) fn build_stage_a_questions(
    questions: &[tb_gardener::DecisionQuestion],
) -> Vec<tb_app::llm_port::DecisionQuestion> {
    questions
        .iter()
        .map(|q| match &q.kind {
            DecisionQuestionKind::Predicate => tb_app::llm_port::DecisionQuestion::Predicate {
                name: q.key.clone(),
                instructions: q.prompt.clone(),
            },
            DecisionQuestionKind::Choice { options } => {
                let mut choices: Vec<tb_app::llm_port::DecisionChoice> = options
                    .iter()
                    .map(|v| tb_app::llm_port::DecisionChoice {
                        value: v.clone(),
                        description: format!("Category '{v}'"),
                    })
                    .collect();
                if choices.len() == 1 {
                    choices.push(tb_app::llm_port::DecisionChoice {
                        value: "__other__".to_owned(),
                        description: "None of the above".to_owned(),
                    });
                }
                tb_app::llm_port::DecisionQuestion::Choice {
                    name: q.key.clone(),
                    instructions: q.prompt.clone(),
                    choices,
                }
            }
            DecisionQuestionKind::Score => tb_app::llm_port::DecisionQuestion::Score {
                name: q.key.clone(),
                instructions: q.prompt.clone(),
                levels: (0..q.levels)
                    .map(|i| tb_app::llm_port::ScoreLevel {
                        label: format!("level_{i}"),
                        description: format!("Ordinal level {i} of {}", q.levels),
                    })
                    .collect(),
            },
        })
        .collect()
}

pub(super) fn build_stage_c_questions(
    expr: &PredicateExpr,
) -> Vec<tb_app::llm_port::DecisionQuestion> {
    let mut sets = JudgeQuestionSets {
        predicates: BTreeSet::new(),
        scores: BTreeSet::new(),
        choices: BTreeMap::new(),
        need_default_predicate: false,
    };
    collect_judge_questions(expr, &mut sets);
    if sets.need_default_predicate && sets.predicates.is_empty() {
        sets.predicates.insert("quality_ok".to_owned());
    }
    let mut out = Vec::new();
    for key in sets.predicates {
        out.push(tb_app::llm_port::DecisionQuestion::Predicate {
            name: key,
            instructions:
                "Does the staged note preserve original facts, valid structure, and improve clarity?"
                    .to_owned(),
        });
    }
    for key in sets.scores {
        out.push(tb_app::llm_port::DecisionQuestion::Score {
            name: key,
            instructions:
                "Rate overall quality of the staged note (1..=5 scale, 0-based expected value)."
                    .to_owned(),
            levels: (0..5)
                .map(|i| tb_app::llm_port::ScoreLevel {
                    label: format!("level_{}", i + 1),
                    description: format!("Quality level {} of 5", i + 1),
                })
                .collect(),
        });
    }
    for (key, allowed) in sets.choices {
        let mut opts: Vec<tb_app::llm_port::DecisionChoice> = allowed
            .into_iter()
            .map(|value| tb_app::llm_port::DecisionChoice {
                description: format!("Allowed classification '{value}'"),
                value,
            })
            .collect();
        if opts.len() == 1 {
            opts.push(tb_app::llm_port::DecisionChoice {
                value: "__other__".to_owned(),
                description: "None of the allowed choices fit".to_owned(),
            });
        }
        out.push(tb_app::llm_port::DecisionQuestion::Choice {
            name: key,
            instructions: "Select the single best classification for the staged note.".to_owned(),
            choices: opts,
        });
    }
    out
}

pub(super) async fn call_decisions(
    clients: &ProviderClients<'_>,
    provider: &ResolvedProvider,
    payload: &EgressPayloadRef<'_>,
    input_and_questions: (String, Vec<tb_app::llm_port::DecisionQuestion>),
) -> Result<tb_app::llm_port::DecisionOutcome, tb_app::llm_port::LlmError> {
    let (input, questions) = input_and_questions;
    let req = match payload {
        EgressPayloadRef::Cloud(p) => decision_request_cloud(p, &provider.model, input, questions),
        EgressPayloadRef::Local(p) => decision_request_local(p, &provider.model, input, questions),
    };
    dispatch_decision_request(clients, provider, &req).await
}

pub(super) async fn dispatch_decision_request(
    clients: &ProviderClients<'_>,
    provider: &ResolvedProvider,
    req: &tb_app::llm_port::DecisionRequest,
) -> Result<tb_app::llm_port::DecisionOutcome, tb_app::llm_port::LlmError> {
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

pub(super) async fn call_generation(
    clients: &ProviderClients<'_>,
    provider: &ResolvedProvider,
    payload: &EgressPayloadRef<'_>,
    (system, prompt): (Option<String>, String),
) -> Result<tb_app::llm_port::GenerationResponse, tb_app::llm_port::LlmError> {
    let req = match payload {
        EgressPayloadRef::Cloud(p) => {
            generation_request_cloud(p, &provider.model, system, prompt, 4096, false)
        }
        EgressPayloadRef::Local(p) => {
            generation_request_local(p, &provider.model, system, prompt, 4096, false)
        }
    };
    let kind_lower = provider.kind.to_ascii_lowercase();
    if kind_lower == "anthropic" {
        return match &provider.endpoint {
            ResolvedEndpoint::Cloud(ep) => {
                clients
                    .anthropic
                    .messages(ep, provider.secret.as_ref(), &req)
                    .await
            }
            ResolvedEndpoint::Loopback(ep) => {
                clients
                    .anthropic
                    .messages(ep, provider.secret.as_ref(), &req)
                    .await
            }
        };
    }
    let use_responses = kind_lower == "openai" || kind_lower == "openai-responses";
    match (&provider.endpoint, use_responses) {
        (ResolvedEndpoint::Cloud(ep), true) => {
            clients
                .openai
                .responses(ep, provider.secret.as_ref(), &req)
                .await
        }
        (ResolvedEndpoint::Loopback(ep), true) => {
            clients
                .openai
                .responses(ep, provider.secret.as_ref(), &req)
                .await
        }
        (ResolvedEndpoint::Cloud(ep), false) => {
            clients
                .openai
                .chat_completions(ep, provider.secret.as_ref(), &req)
                .await
        }
        (ResolvedEndpoint::Loopback(ep), false) => {
            clients
                .openai
                .chat_completions(ep, provider.secret.as_ref(), &req)
                .await
        }
    }
}
