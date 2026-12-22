//! Shared JSON encoding/decoding helpers for keyed decision endpoints
//! (`/v1/systemone` and Gemini `/v1beta/decisions`).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use tb_app::llm_port::{
    ChoiceAnswer, DecisionChoice, DecisionOutcome, DecisionQuestion, DecisionRequest, LlmError,
    LlmUsage, PredicateAnswer, ScoreAnswer, ScoreLevel,
};

pub(crate) fn parse_err(msg: impl Into<String>) -> LlmError {
    LlmError::Parse(msg.into())
}

pub(crate) fn encode_keyed_questions(
    questions: &[DecisionQuestion],
    max_score_levels: usize,
    explicit_noul_criteria: bool,
) -> Result<Value, LlmError> {
    let mut out = Map::with_capacity(questions.len());
    for q in questions {
        out.insert(
            q.name().to_owned(),
            encode_question_item(q, max_score_levels, explicit_noul_criteria)?,
        );
    }
    Ok(Value::Object(out))
}

fn encode_question_item(
    q: &DecisionQuestion,
    max_score_levels: usize,
    explicit_noul_criteria: bool,
) -> Result<Value, LlmError> {
    match q {
        DecisionQuestion::Predicate { instructions, .. } => {
            let mut obj = json!({ "type": "noul", "instructions": instructions });
            if explicit_noul_criteria {
                obj["criteria"] = json!({
                    "true": "the condition holds",
                    "false": "the condition does not hold"
                });
            }
            Ok(obj)
        }
        DecisionQuestion::Choice {
            instructions,
            choices,
            ..
        } => {
            let criteria: Map<String, Value> = choices
                .iter()
                .map(|c| {
                    let desc = if c.description.trim().is_empty() {
                        Value::Null
                    } else {
                        Value::String(c.description.clone())
                    };
                    (c.value.clone(), desc)
                })
                .collect();
            Ok(json!({
                "type": "choice",
                "instructions": instructions,
                "criteria": criteria
            }))
        }
        DecisionQuestion::Score {
            name,
            instructions,
            levels,
        } => {
            if levels.len() > max_score_levels {
                return Err(LlmError::PolicyViolation(format!(
                    "score '{name}' has {} levels (endpoint max is {max_score_levels})",
                    levels.len()
                )));
            }
            let criteria: Vec<String> = levels
                .iter()
                .map(|l| {
                    if l.description.trim().is_empty() {
                        l.label.clone()
                    } else {
                        l.description.clone()
                    }
                })
                .collect();
            Ok(json!({
                "type": "score",
                "instructions": instructions,
                "criteria": criteria
            }))
        }
    }
}

fn check_prob(v: f64, label: &str) -> Result<f64, LlmError> {
    if v.is_finite() && (0.0..=1.0).contains(&v) {
        Ok(v)
    } else {
        Err(parse_err(format!("'{label}' out of [0,1]: {v}")))
    }
}

fn opt_confidence(v: &Value) -> Result<Option<f64>, LlmError> {
    match v.get("confidence") {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => {
            let p = raw
                .as_f64()
                .ok_or_else(|| parse_err("non-numeric 'confidence'".to_owned()))?;
            check_prob(p, "confidence").map(Some)
        }
    }
}

fn decode_predicate(name: &str, raw: &Value) -> Result<PredicateAnswer, LlmError> {
    if let Some(p) = raw.as_f64() {
        return Ok(PredicateAnswer {
            name: name.to_owned(),
            probability: check_prob(p, name)?,
            confidence: None,
        });
    }
    let prob = ["noul", "probability", "prob", "p"]
        .iter()
        .find_map(|k| raw.get(*k).and_then(Value::as_f64))
        .ok_or_else(|| parse_err(format!("missing predicate probability for '{name}'")))?;
    Ok(PredicateAnswer {
        name: name.to_owned(),
        probability: check_prob(prob, name)?,
        confidence: opt_confidence(raw)?,
    })
}

fn validate_known_choice(
    name: &str,
    choices: &[DecisionChoice],
    key: &str,
) -> Result<(), LlmError> {
    if choices.iter().any(|c| c.value == key) {
        Ok(())
    } else {
        Err(parse_err(format!("'{name}' unknown choice '{key}'")))
    }
}

fn parse_choice_probs(
    name: &str,
    choices: &[DecisionChoice],
    raw: &Value,
) -> Result<Vec<(String, f64)>, LlmError> {
    let mut probs = Vec::new();
    match raw.get("probabilities") {
        Some(Value::Object(map)) => {
            for (k, val) in map {
                validate_known_choice(name, choices, k)?;
                let p = val
                    .as_f64()
                    .ok_or_else(|| parse_err(format!("non-numeric prob for '{k}'")))?;
                probs.push((k.clone(), check_prob(p, k)?));
            }
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                let k = item
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| parse_err(format!("'{name}' choice missing 'value'")))?;
                validate_known_choice(name, choices, k)?;
                let p = item
                    .get("probability")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| parse_err(format!("'{name}' missing 'probability'")))?;
                probs.push((k.to_owned(), check_prob(p, k)?));
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err(parse_err(format!("invalid probabilities for '{name}'"))),
    }
    Ok(probs)
}

fn decode_choice(
    name: &str,
    choices: &[DecisionChoice],
    raw: &Value,
) -> Result<ChoiceAnswer, LlmError> {
    if let Some(s) = raw.as_str() {
        validate_known_choice(name, choices, s)?;
        return Ok(ChoiceAnswer {
            name: name.to_owned(),
            choice: s.to_owned(),
            probabilities: Vec::new(),
            confidence: None,
        });
    }
    let probabilities = parse_choice_probs(name, choices, raw)?;
    let choice = ["choice", "answer", "value"]
        .iter()
        .find_map(|k| raw.get(*k).and_then(Value::as_str))
        .map(str::to_owned)
        .or_else(|| {
            probabilities
                .iter()
                .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(k, _)| k.clone())
        })
        .ok_or_else(|| parse_err(format!("missing 'choice' for '{name}'")))?;
    validate_known_choice(name, choices, &choice)?;
    Ok(ChoiceAnswer {
        name: name.to_owned(),
        choice,
        probabilities,
        confidence: opt_confidence(raw)?,
    })
}

fn parse_score_probs(name: &str, count: usize, raw: &Value) -> Result<Vec<f64>, LlmError> {
    let mut probs = vec![0.0; count];
    match raw.get("probabilities") {
        Some(Value::Object(map)) => {
            for (k, val) in map {
                let idx = k
                    .parse::<usize>()
                    .ok()
                    .filter(|i| *i < count)
                    .ok_or_else(|| parse_err(format!("'{name}' score key '{k}' invalid")))?;
                let p = val
                    .as_f64()
                    .ok_or_else(|| parse_err(format!("non-numeric level prob for '{name}'")))?;
                probs[idx] = check_prob(p, k)?;
            }
        }
        Some(Value::Array(arr)) => {
            for (i, item) in arr.iter().enumerate() {
                let (idx, p) = parse_score_array_entry(name, count, i, item)?;
                probs[idx] = p;
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => return Err(parse_err(format!("invalid score probs for '{name}'"))),
    }
    Ok(probs)
}

fn parse_score_array_entry(
    name: &str,
    count: usize,
    pos: usize,
    item: &Value,
) -> Result<(usize, f64), LlmError> {
    if let Some(p) = item.as_f64() {
        if pos >= count {
            return Err(parse_err(format!("'{name}' too many score probabilities")));
        }
        return Ok((pos, check_prob(p, name)?));
    }
    let idx = item
        .get("value")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|v| *v < count)
        .ok_or_else(|| parse_err(format!("'{name}' invalid score level index")))?;
    let p = item
        .get("probability")
        .and_then(Value::as_f64)
        .ok_or_else(|| parse_err(format!("'{name}' missing probability")))?;
    Ok((idx, check_prob(p, name)?))
}

fn is_valid_score_value(score: f64, max_score: f64) -> bool {
    score.is_finite() && score >= -1e-9 && score <= max_score + 1e-9
}

fn decode_score(name: &str, levels: &[ScoreLevel], raw: &Value) -> Result<ScoreAnswer, LlmError> {
    let max_score = (levels.len().saturating_sub(1)) as f64;
    let score = raw
        .as_f64()
        .or_else(|| raw.get("score").and_then(Value::as_f64))
        .ok_or_else(|| parse_err(format!("missing 'score' for '{name}'")))?;
    if !is_valid_score_value(score, max_score) {
        return Err(parse_err(format!("'{name}' score out of range: {score}")));
    }
    Ok(ScoreAnswer {
        name: name.to_owned(),
        score: score.clamp(0.0, max_score),
        probabilities: parse_score_probs(name, levels.len(), raw)?,
        confidence: opt_confidence(raw)?,
    })
}

pub(crate) fn parse_usage_flexible(u: Option<&Value>) -> LlmUsage {
    let Some(u) = u else {
        return LlmUsage::default();
    };
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| u.get(*k).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    let input_tokens = pick(&["total_input_tokens", "input_tokens", "prompt_tokens"]);
    let output_tokens = pick(&["total_output_tokens", "output_tokens", "completion_tokens"]);
    let total_tokens = u
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    LlmUsage {
        input_tokens,
        output_tokens,
        total_tokens,
    }
}

pub(crate) fn parse_modality_usage(u: Option<&Value>) -> Vec<(String, u64)> {
    let Some(arr) = u
        .and_then(|v| v.get("input_tokens_by_modality"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let modality = item.get("modality").and_then(Value::as_str)?.to_owned();
            let tokens = item.get("tokens").and_then(Value::as_u64)?;
            Some((modality, tokens))
        })
        .collect()
}

fn collect_answer_entries(answers_val: &Value) -> Result<Vec<(&str, &Value)>, LlmError> {
    match answers_val {
        Value::Object(map) => Ok(map.iter().map(|(k, v)| (k.as_str(), v)).collect()),
        Value::Array(arr) => arr
            .iter()
            .map(|item| {
                let id = item
                    .get("id")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| parse_err("array answer entry missing 'id'/'name'"))?;
                Ok((id, item))
            })
            .collect(),
        _ => Err(parse_err("'answers' must be an object or array")),
    }
}

pub(crate) fn parse_keyed_decision_response(
    req: &DecisionRequest,
    body: &Value,
) -> Result<DecisionOutcome, LlmError> {
    let answers_val = body
        .get("answers")
        .or_else(|| body.get("results"))
        .ok_or_else(|| parse_err("missing 'answers' in decision response"))?;
    let by_name: BTreeMap<&str, &DecisionQuestion> =
        req.questions.iter().map(|q| (q.name(), q)).collect();
    let entries = collect_answer_entries(answers_val)?;

    let mut outcome = DecisionOutcome {
        model: body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&req.model)
            .to_string(),
        usage: parse_usage_flexible(body.get("usage")),
        modality_usage: parse_modality_usage(body.get("usage")),
        ..DecisionOutcome::default()
    };
    let mut seen = BTreeSet::new();
    for (name, raw) in entries {
        let question = by_name
            .get(name)
            .ok_or_else(|| parse_err(format!("answer for unknown question '{name}'")))?;
        if !seen.insert(name) {
            return Err(parse_err(format!("duplicate answer for '{name}'")));
        }
        decode_question_into_outcome(question, name, raw, &mut outcome)?;
    }
    if seen.len() != req.questions.len() {
        return Err(parse_err("response is missing answers for some questions"));
    }
    Ok(outcome)
}

fn decode_question_into_outcome(
    question: &DecisionQuestion,
    name: &str,
    raw: &Value,
    outcome: &mut DecisionOutcome,
) -> Result<(), LlmError> {
    match question {
        DecisionQuestion::Predicate { .. } => {
            outcome.predicates.push(decode_predicate(name, raw)?);
        }
        DecisionQuestion::Choice { choices, .. } => {
            outcome.choices.push(decode_choice(name, choices, raw)?);
        }
        DecisionQuestion::Score { levels, .. } => {
            outcome.scores.push(decode_score(name, levels, raw)?);
        }
    }
    Ok(())
}
