//! Provider resolution, egress payload wrappers, Stage C question building, and HTTP client bridges.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use tb_gardener::{GardenerPolicy, PredicateExpr, ProviderRef};
use tb_llm::{
    AnthropicClient, CloudEndpoint, LoopbackEndpoint, OpenAiClient, RedactedSecret,
    decision_request_cloud, decision_request_local, generation_request_cloud,
    generation_request_local,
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
}

pub(super) struct IntakeProviders {
    pub(super) local: Option<ResolvedProvider>,
    pub(super) cloud: Option<ResolvedProvider>,
    pub(super) judge: Option<ResolvedProvider>,
}

pub(super) struct ProviderClients<'a> {
    pub(super) openai: &'a OpenAiClient,
    pub(super) anthropic: &'a AnthropicClient,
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
    api_key_file: Option<&Path>,
) -> IntakeProviders {
    let local = match (&policy.providers.local, local_override) {
        (Some(pref), ov) => Some(resolve_provider_or_exit(
            pref,
            true,
            ov,
            api_key_file,
            "local",
        )),
        (None, Some(url)) => Some(default_local_override(url)),
        (None, None) => None,
    };
    let cloud = match (&policy.providers.cloud, cloud_override) {
        (Some(pref), ov) => Some(resolve_provider_or_exit(
            pref,
            false,
            ov,
            api_key_file,
            "cloud",
        )),
        (None, Some(url)) => Some(default_cloud_override(url, api_key_file)),
        (None, None) => None,
    };
    let judge = policy
        .providers
        .judge
        .as_ref()
        .map(|pref| resolve_provider_or_exit(pref, false, None, api_key_file, "judge"));
    IntakeProviders {
        local,
        cloud,
        judge,
    }
}

fn resolve_provider_or_exit(
    pref: &ProviderRef,
    force_loopback: bool,
    url_override: Option<&str>,
    api_key_file: Option<&Path>,
    role: &str,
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

fn resolve_endpoint_url(endpoint_ref: &str) -> Result<String, String> {
    let key = upper_snake(endpoint_ref);
    for env_name in [
        format!("TWOBRAIN_GARDENER_ENDPOINT_{key}"),
        format!("TWOBRAIN_ENDPOINT_{key}"),
    ] {
        if let Ok(val) = std::env::var(&env_name)
            && !val.trim().is_empty()
        {
            return Ok(val.trim().to_owned());
        }
    }
    if endpoint_ref
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && let Ok(val) = std::env::var(endpoint_ref)
        && !val.trim().is_empty()
    {
        return Ok(val.trim().to_owned());
    }
    match endpoint_ref.to_ascii_lowercase().as_str() {
        "openai" | "openai_default" => Ok("https://api.openai.com".to_owned()),
        "anthropic" | "anthropic_default" => Ok("https://api.anthropic.com".to_owned()),
        "ollama" | "ollama_local" => Ok("http://127.0.0.1:11434".to_owned()),
        "llama_cpp" | "llama-cpp" | "llama_server" | "llama-server" => {
            Ok("http://127.0.0.1:8080".to_owned())
        }
        "vllm" => Ok("http://127.0.0.1:8000".to_owned()),
        _ => Err(format!(
            "cannot resolve symbolic endpoint_ref '{endpoint_ref}' (set TWOBRAIN_ENDPOINT_{key} or pass --local-endpoint / --cloud-endpoint)"
        )),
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
    let fallback_env = if kind.eq_ignore_ascii_case("anthropic") {
        "ANTHROPIC_API_KEY"
    } else {
        "OPENAI_API_KEY"
    };
    if let Ok(raw) = std::env::var(fallback_env)
        && !raw.trim().is_empty()
    {
        return RedactedSecret::new(raw.trim())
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

fn resolve_provider_ref(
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
        PredicateExpr::PredicateGte { key, .. } => {
            sets.predicates.insert(key.clone());
        }
        PredicateExpr::ScoreGte { key, .. } => {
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
    client: &OpenAiClient,
    provider: &ResolvedProvider,
    payload: &EgressPayloadRef<'_>,
    input_and_questions: (String, Vec<tb_app::llm_port::DecisionQuestion>),
) -> Result<tb_app::llm_port::DecisionOutcome, tb_app::llm_port::LlmError> {
    let (input, questions) = input_and_questions;
    let req = match payload {
        EgressPayloadRef::Cloud(p) => decision_request_cloud(p, &provider.model, input, questions),
        EgressPayloadRef::Local(p) => decision_request_local(p, &provider.model, input, questions),
    };
    match &provider.endpoint {
        ResolvedEndpoint::Cloud(ep) => client.decisions(ep, provider.secret.as_ref(), &req).await,
        ResolvedEndpoint::Loopback(ep) => {
            client.decisions(ep, provider.secret.as_ref(), &req).await
        }
    }
}

pub(super) async fn call_generation(
    clients: &ProviderClients<'_>,
    provider: &ResolvedProvider,
    payload: &EgressPayloadRef<'_>,
    prompt: String,
) -> Result<tb_app::llm_port::GenerationResponse, tb_app::llm_port::LlmError> {
    let req = match payload {
        EgressPayloadRef::Cloud(p) => {
            generation_request_cloud(p, &provider.model, None, prompt, 4096, false)
        }
        EgressPayloadRef::Local(p) => {
            generation_request_local(p, &provider.model, None, prompt, 4096, false)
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
