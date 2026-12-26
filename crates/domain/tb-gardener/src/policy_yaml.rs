//! YAML loader for `2brain.gardener-policy/v1`.

use std::collections::{BTreeMap, BTreeSet};

use saphyr::{LoadableYamlNode, Scalar, Yaml};
use tb_syntax::FrontmatterValue;

use crate::fsm::{
    DecisionQuestion, DecisionQuestionKind, PredicateExpr, StageRole, StageSpec, StageTransition,
    Target,
};
use crate::policy::{
    DlpPolicy, FsmPolicy, GardenerPolicy, HygienePolicy, MAX_PREDICATE_DEPTH, POLICY_SCHEMA,
    PolicyError, ProviderRef, ProvidersPolicy, invalid,
};

type Map = BTreeMap<String, FrontmatterValue>;

/// Parse and validate a `2brain.gardener-policy/v1` YAML document.
///
/// Absent sections and fields take the generic defaults; present ones replace them.
///
/// # Errors
/// [`PolicyError`] for malformed YAML, schema mismatch, unknown keys, wrong types, or any
/// validation failure.
pub fn parse_policy_yaml(source: &str) -> Result<GardenerPolicy, PolicyError> {
    reject_duplicate_block_keys(source)?;
    let docs = Yaml::load_from_str(source).map_err(|e| PolicyError::Yaml(e.to_string()))?;
    let mut docs = docs.into_iter();
    let root = docs
        .next()
        .ok_or_else(|| PolicyError::Yaml("empty document".to_owned()))?;
    if docs.next().is_some() {
        return Err(PolicyError::Yaml(
            "expected a single YAML document".to_owned(),
        ));
    }
    let value = convert(root, "")?;
    let root = Obj::from_value(&value, String::new())?;
    root.only(&["schema", "dlp", "fsm", "hygiene", "providers"])?;
    let schema = root.string("schema")?.unwrap_or_default();
    if schema != POLICY_SCHEMA {
        return Err(PolicyError::Schema { found: schema });
    }
    let mut policy = GardenerPolicy::default();
    if let Some(obj) = root.obj("dlp")? {
        policy.dlp = parse_dlp(&obj)?;
    }
    if let Some(obj) = root.obj("fsm")? {
        policy.fsm = parse_fsm(&obj)?;
    }
    if let Some(obj) = root.obj("hygiene")? {
        policy.hygiene = parse_hygiene(&obj)?;
    }
    if let Some(obj) = root.obj("providers")? {
        policy.providers = parse_providers(&obj)?;
    }
    policy.validate()?;
    Ok(policy)
}

/// `saphyr` keeps the last value of a repeated mapping key, which would let a stray duplicate
/// silently replace a DLP rule list. This line scanner rejects repeated keys in block mappings
/// (flow `{a: 1, a: 2}` mappings are not covered).
pub(crate) fn reject_duplicate_block_keys(source: &str) -> Result<(), PolicyError> {
    let mut stack: Vec<(usize, BTreeSet<String>)> = Vec::new();
    let mut block_scalar_parent: Option<usize> = None;
    for (line_no, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "---" || trimmed == "..." {
            stack.clear();
            block_scalar_parent = None;
            continue;
        }
        let col = line.len() - trimmed.len();
        if block_scalar_parent.is_some_and(|parent| col > parent) {
            continue;
        }
        block_scalar_parent = None;
        let (col, content) = strip_list_prefixes(col, trimmed, &mut stack);
        let Some((key, value)) = split_block_key(content) else {
            continue;
        };
        record_block_key(line_no, col, key, &mut stack)?;
        if value.starts_with('|') || value.starts_with('>') {
            block_scalar_parent = Some(col);
        }
    }
    Ok(())
}

fn strip_list_prefixes<'a>(
    mut col: usize,
    mut content: &'a str,
    stack: &mut Vec<(usize, BTreeSet<String>)>,
) -> (usize, &'a str) {
    while let Some(rest) = content.strip_prefix("- ") {
        stack.retain(|(indent, _)| *indent <= col);
        let after = rest.trim_start();
        col += 2 + (rest.len() - after.len());
        content = after;
    }
    (col, content)
}

fn record_block_key(
    line_no: usize,
    col: usize,
    key: String,
    stack: &mut Vec<(usize, BTreeSet<String>)>,
) -> Result<(), PolicyError> {
    while stack.last().is_some_and(|(indent, _)| *indent > col) {
        stack.pop();
    }
    match stack.last_mut() {
        Some((indent, keys)) if *indent == col => {
            if !keys.insert(key.clone()) {
                return Err(invalid(
                    format!("line {}", line_no + 1),
                    format!("duplicate key `{key}`"),
                ));
            }
        }
        _ => stack.push((col, BTreeSet::from([key]))),
    }
    Ok(())
}

/// Split a block-mapping entry `key: value`; `None` for anything else (flow nodes, scalars).
fn split_block_key(content: &str) -> Option<(String, &str)> {
    if content.starts_with(['{', '[', '?', '&', '*', '!']) {
        return None;
    }
    let (key, rest) =
        if let Some(quote) = content.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            let end = content[1..].find(quote)? + 1;
            (content[1..end].to_owned(), &content[end + 1..])
        } else {
            let mut search = 0;
            let colon = loop {
                let at = search + content[search..].find(':')?;
                let after = &content[at + 1..];
                if after.is_empty() || after.starts_with(' ') {
                    break at;
                }
                search = at + 1;
            };
            (content[..colon].trim_end().to_owned(), &content[colon..])
        };
    let rest = rest.strip_prefix(':')?;
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    Some((key, rest.trim_start()))
}

fn convert(value: Yaml<'_>, path: &str) -> Result<FrontmatterValue, PolicyError> {
    Ok(match value {
        Yaml::Value(Scalar::Null) => FrontmatterValue::Null,
        Yaml::Value(Scalar::Boolean(b)) => FrontmatterValue::Bool(b),
        Yaml::Value(Scalar::Integer(i)) => FrontmatterValue::Int(i),
        Yaml::Value(Scalar::FloatingPoint(f)) => FrontmatterValue::Float(f.into_inner()),
        Yaml::Value(Scalar::String(s)) => FrontmatterValue::String(s.into_owned()),
        Yaml::Representation(s, _, _) => FrontmatterValue::String(s.into_owned()),
        Yaml::Tagged(_, inner) => convert(*inner, path)?,
        Yaml::Sequence(seq) => FrontmatterValue::Seq(
            seq.into_iter()
                .map(|item| convert(item, path))
                .collect::<Result<_, _>>()?,
        ),
        Yaml::Mapping(map) => convert_mapping(map, path)?,
        Yaml::Alias(_) | Yaml::BadValue => {
            return Err(invalid(path, "aliases and invalid nodes are not allowed"));
        }
    })
}

fn convert_mapping(map: saphyr::Mapping<'_>, path: &str) -> Result<FrontmatterValue, PolicyError> {
    let mut out = Map::new();
    for (key, value) in map {
        let key = match key {
            Yaml::Value(Scalar::String(s)) => s.into_owned(),
            Yaml::Value(Scalar::Integer(i)) => i.to_string(),
            Yaml::Value(Scalar::Boolean(b)) => b.to_string(),
            _ => return Err(invalid(path, "mapping keys must be scalars")),
        };
        let child_path = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        if out.insert(key, convert(value, &child_path)?).is_some() {
            return Err(invalid(child_path, "duplicate key"));
        }
    }
    Ok(FrontmatterValue::Map(out))
}

struct Obj<'a> {
    fields: &'a Map,
    path: String,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "YAML integers in policy thresholds are small; exactness above 2^53 is irrelevant"
)]
fn number(value: &FrontmatterValue, path: &str) -> Result<f64, PolicyError> {
    let n = match value {
        FrontmatterValue::Int(i) => *i as f64,
        FrontmatterValue::Float(f) => *f,
        _ => {
            return Err(PolicyError::WrongType {
                path: path.to_owned(),
                expected: "a number",
            });
        }
    };
    if n.is_finite() {
        Ok(n)
    } else {
        Err(invalid(path, "number must be finite"))
    }
}

impl<'a> Obj<'a> {
    fn from_value(value: &'a FrontmatterValue, path: String) -> Result<Self, PolicyError> {
        match value {
            FrontmatterValue::Map(fields) => Ok(Self { fields, path }),
            _ => Err(PolicyError::WrongType {
                path,
                expected: "a mapping",
            }),
        }
    }

    fn sub(&self, key: &str) -> String {
        if self.path.is_empty() {
            key.to_owned()
        } else {
            format!("{}.{key}", self.path)
        }
    }

    fn only(&self, allowed: &[&str]) -> Result<(), PolicyError> {
        match self
            .fields
            .keys()
            .find(|key| !allowed.contains(&key.as_str()))
        {
            Some(key) => Err(PolicyError::UnknownKey {
                path: self.path.clone(),
                key: key.clone(),
            }),
            None => Ok(()),
        }
    }

    fn get(&self, key: &str) -> Option<&'a FrontmatterValue> {
        match self.fields.get(key) {
            None | Some(FrontmatterValue::Null) => None,
            Some(value) => Some(value),
        }
    }

    fn string(&self, key: &str) -> Result<Option<String>, PolicyError> {
        match self.get(key) {
            None => Ok(None),
            Some(FrontmatterValue::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(PolicyError::WrongType {
                path: self.sub(key),
                expected: "a string",
            }),
        }
    }

    fn required_string(&self, key: &str) -> Result<String, PolicyError> {
        self.string(key)?.ok_or_else(|| PolicyError::MissingField {
            path: self.sub(key),
        })
    }

    fn float(&self, key: &str) -> Result<Option<f64>, PolicyError> {
        self.get(key)
            .map(|value| number(value, &self.sub(key)))
            .transpose()
    }

    fn bool(&self, key: &str) -> Result<Option<bool>, PolicyError> {
        match self.get(key) {
            None => Ok(None),
            Some(FrontmatterValue::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(PolicyError::WrongType {
                path: self.sub(key),
                expected: "a boolean",
            }),
        }
    }

    fn uint(&self, key: &str) -> Result<Option<u64>, PolicyError> {
        match self.get(key) {
            None => Ok(None),
            Some(FrontmatterValue::Int(i)) => u64::try_from(*i)
                .map(Some)
                .map_err(|_| invalid(self.sub(key), "must be non-negative")),
            Some(_) => Err(PolicyError::WrongType {
                path: self.sub(key),
                expected: "an integer",
            }),
        }
    }

    fn strings(&self, key: &str) -> Result<Option<Vec<String>>, PolicyError> {
        match self.get(key) {
            None => Ok(None),
            Some(FrontmatterValue::Seq(items)) => items
                .iter()
                .map(|item| match item {
                    FrontmatterValue::String(s) => Ok(s.clone()),
                    _ => Err(PolicyError::WrongType {
                        path: self.sub(key),
                        expected: "a list of strings",
                    }),
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some),
            Some(_) => Err(PolicyError::WrongType {
                path: self.sub(key),
                expected: "a list of strings",
            }),
        }
    }

    fn obj(&self, key: &str) -> Result<Option<Obj<'a>>, PolicyError> {
        self.get(key)
            .map(|value| Obj::from_value(value, self.sub(key)))
            .transpose()
    }

    fn entries(&self) -> impl Iterator<Item = (&'a String, &'a FrontmatterValue)> {
        self.fields.iter()
    }

    fn single_entry(&self) -> Result<(&'a String, &'a FrontmatterValue), PolicyError> {
        if self.fields.len() != 1 {
            return Err(invalid(
                &self.path,
                "a predicate must have exactly one operator key",
            ));
        }
        self.fields
            .iter()
            .next()
            .ok_or_else(|| invalid(&self.path, "empty predicate"))
    }
}

fn to_usize(value: u64, path: &str) -> Result<usize, PolicyError> {
    usize::try_from(value).map_err(|_| invalid(path, "value too large"))
}

fn parse_dlp(obj: &Obj<'_>) -> Result<DlpPolicy, PolicyError> {
    obj.only(&[
        "tier1_phrases",
        "tier1_regexes",
        "tier2_phrases",
        "tier2_path_patterns",
        "tier2_regexes",
        "redact_regexes",
        "entropy",
        "allow_multimodal_cloud_egress",
        "max_media_bytes",
        "allowed_media_mimes",
    ])?;
    let mut policy = DlpPolicy::default();
    policy.tier1_phrases = obj
        .strings("tier1_phrases")?
        .unwrap_or(policy.tier1_phrases);
    policy.tier1_regexes = obj
        .strings("tier1_regexes")?
        .unwrap_or(policy.tier1_regexes);
    policy.tier2_phrases = obj
        .strings("tier2_phrases")?
        .unwrap_or(policy.tier2_phrases);
    policy.tier2_path_patterns = obj
        .strings("tier2_path_patterns")?
        .unwrap_or(policy.tier2_path_patterns);
    policy.tier2_regexes = obj
        .strings("tier2_regexes")?
        .unwrap_or(policy.tier2_regexes);
    policy.redact_regexes = obj
        .strings("redact_regexes")?
        .unwrap_or(policy.redact_regexes);
    if let Some(v) = obj.bool("allow_multimodal_cloud_egress")? {
        policy.allow_multimodal_cloud_egress = v;
    }
    if let Some(v) = obj.uint("max_media_bytes")? {
        policy.max_media_bytes = to_usize(v, &obj.sub("max_media_bytes"))?;
    }
    if let Some(mimes) = obj.strings("allowed_media_mimes")? {
        policy.allowed_media_mimes = mimes;
    }
    if let Some(entropy) = obj.obj("entropy")? {
        entropy.only(&["threshold", "min_len"])?;
        if let Some(v) = entropy.float("threshold")? {
            policy.entropy.threshold = v;
        }
        if let Some(v) = entropy.uint("min_len")? {
            policy.entropy.min_len = to_usize(v, &entropy.sub("min_len"))?;
        }
    }
    Ok(policy)
}

fn parse_fsm_thresholds(obj: &Obj<'_>, policy: &mut FsmPolicy) -> Result<(), PolicyError> {
    if let Some(t) = obj.obj("thresholds")? {
        t.only(&[
            "decision_go_min",
            "decision_skip_max",
            "min_confidence",
            "min_confidence_spread",
        ])?;
        if let Some(v) = t.float("decision_go_min")? {
            policy.thresholds.decision_go_min = v;
        }
        if let Some(v) = t.float("decision_skip_max")? {
            policy.thresholds.decision_skip_max = v;
        }
        if let Some(v) = t.float("min_confidence")? {
            policy.thresholds.min_confidence = Some(v);
        }
        if let Some(v) = t.float("min_confidence_spread")? {
            policy.thresholds.min_confidence_spread = Some(v);
        }
    }
    Ok(())
}

fn parse_fsm_budget(obj: &Obj<'_>, policy: &mut FsmPolicy) -> Result<(), PolicyError> {
    if let Some(b) = obj.obj("budget")? {
        b.only(&[
            "max_tokens_per_note",
            "max_cost_usd",
            "max_generation_attempts",
        ])?;
        if let Some(v) = b.uint("max_tokens_per_note")? {
            policy.budget.max_tokens_per_note = v;
        }
        if let Some(v) = b.float("max_cost_usd")? {
            policy.budget.max_cost_usd = v;
        }
        if let Some(v) = b.uint("max_generation_attempts")? {
            policy.budget.max_generation_attempts = u32::try_from(v)
                .map_err(|_| invalid(b.sub("max_generation_attempts"), "value too large"))?;
        }
    }
    Ok(())
}

fn parse_fsm(obj: &Obj<'_>) -> Result<FsmPolicy, PolicyError> {
    obj.only(&[
        "entry_stage",
        "stages",
        "transitions",
        "thresholds",
        "budget",
    ])?;
    let mut policy = FsmPolicy::default();
    parse_fsm_stages(obj, &mut policy)?;
    if let Some(transitions) = obj.obj("transitions")? {
        for (from, value) in transitions.entries() {
            let t_obj = Obj::from_value(value, transitions.sub(from))?;
            policy
                .transitions
                .insert(from.clone(), parse_transition(&t_obj)?);
        }
    }
    parse_fsm_thresholds(obj, &mut policy)?;
    parse_fsm_budget(obj, &mut policy)?;
    Ok(policy)
}

fn parse_fsm_stages(obj: &Obj<'_>, policy: &mut FsmPolicy) -> Result<(), PolicyError> {
    if let Some(stages) = obj.obj("stages")? {
        policy.stages = BTreeMap::new();
        policy.transitions = BTreeMap::new();
        for (id, value) in stages.entries() {
            let stage_obj = Obj::from_value(value, stages.sub(id))?;
            policy
                .stages
                .insert(id.clone(), parse_stage(id, &stage_obj)?);
        }
        policy.entry_stage = obj.required_string("entry_stage")?;
    } else if let Some(entry) = obj.string("entry_stage")? {
        policy.entry_stage = entry;
    }
    Ok(())
}

fn parse_stage(id: &str, obj: &Obj<'_>) -> Result<StageSpec, PolicyError> {
    obj.only(&["role", "prompt_template", "decision_questions", "gate"])?;
    let role = match obj.string("role")?.as_deref() {
        None | Some("generate") => StageRole::Generate,
        Some("gate") => StageRole::Gate,
        Some(_) => return Err(invalid(obj.sub("role"), "expected `generate` or `gate`")),
    };
    let prompt_template = match role {
        StageRole::Gate => obj.string("prompt_template")?.unwrap_or_default(),
        StageRole::Generate => obj.required_string("prompt_template")?,
    };
    let questions = parse_stage_questions(obj)?;
    let gate_expr = match (obj.get("gate"), role) {
        (Some(value), _) => parse_predicate(value, &obj.sub("gate"), 0)?,
        (None, StageRole::Gate) => PredicateExpr::LocalValid,
        (None, StageRole::Generate) => {
            return Err(PolicyError::MissingField {
                path: obj.sub("gate"),
            });
        }
    };
    Ok(StageSpec {
        id: id.to_owned(),
        role,
        prompt_template,
        decision_questions: questions,
        gate_expr,
    })
}

fn parse_stage_questions(obj: &Obj<'_>) -> Result<Vec<DecisionQuestion>, PolicyError> {
    let mut questions = Vec::new();
    match obj.get("decision_questions") {
        None => Ok(questions),
        Some(FrontmatterValue::Seq(items)) => {
            for (index, item) in items.iter().enumerate() {
                let q =
                    Obj::from_value(item, format!("{}[{index}]", obj.sub("decision_questions")))?;
                q.only(&[
                    "key",
                    "prompt",
                    "levels",
                    "kind",
                    "options",
                    "invert",
                    "min_confidence",
                ])?;
                let kind_str = q.string("kind")?.unwrap_or_else(|| "score".to_owned());
                let (kind, default_levels) = match kind_str.to_ascii_lowercase().as_str() {
                    "score" => (DecisionQuestionKind::Score, None),
                    "predicate" | "noul" => (DecisionQuestionKind::Predicate, Some(2)),
                    "choice" => {
                        let options =
                            q.strings("options")?
                                .ok_or_else(|| PolicyError::MissingField {
                                    path: q.sub("options"),
                                })?;
                        (DecisionQuestionKind::Choice { options }, Some(2))
                    }
                    other => {
                        return Err(invalid(
                            q.sub("kind"),
                            format!(
                                "expected `score`, `predicate`/`noul`, or `choice`, found `{other}`"
                            ),
                        ));
                    }
                };
                let levels = match (q.uint("levels")?, default_levels) {
                    (Some(v), _) => {
                        u32::try_from(v).map_err(|_| invalid(q.sub("levels"), "value too large"))?
                    }
                    (None, Some(d)) => d,
                    (None, None) => {
                        return Err(PolicyError::MissingField {
                            path: q.sub("levels"),
                        });
                    }
                };
                questions.push(DecisionQuestion {
                    key: q.required_string("key")?,
                    prompt: q.required_string("prompt")?,
                    levels,
                    kind,
                    invert: q.bool("invert")?.unwrap_or(false),
                    min_confidence: q.float("min_confidence")?,
                });
            }
            Ok(questions)
        }
        Some(_) => Err(PolicyError::WrongType {
            path: obj.sub("decision_questions"),
            expected: "a list",
        }),
    }
}

fn parse_predicate(
    value: &FrontmatterValue,
    path: &str,
    depth: usize,
) -> Result<PredicateExpr, PolicyError> {
    if depth > MAX_PREDICATE_DEPTH {
        return Err(invalid(path, "gate expression nests too deeply"));
    }
    let obj = Obj::from_value(value, path.to_owned())?;
    let (operator, operand) = obj.single_entry()?;
    let opath = obj.sub(operator);
    match operator.as_str() {
        "all_predicates_gte" => Ok(PredicateExpr::AllPredicatesGte(number(operand, &opath)?)),
        "predicate_gte" | "score_gte" | "confidence_gte" | "predicate_lte" | "score_lte" => {
            parse_bound_predicate(operator, operand, opath)
        }
        "choice_in" => parse_choice_predicate(operand, opath),
        "local_valid" => match operand {
            FrontmatterValue::Bool(true) => Ok(PredicateExpr::LocalValid),
            _ => Err(invalid(opath, "local_valid must be `true`")),
        },
        "and" | "or" => parse_logical_predicate(operator, operand, &opath, depth),
        other => Err(invalid(
            path,
            format!("unknown predicate operator `{other}`"),
        )),
    }
}

fn parse_bound_predicate(
    operator: &str,
    operand: &FrontmatterValue,
    opath: String,
) -> Result<PredicateExpr, PolicyError> {
    let field = if operator.ends_with("_lte") {
        "max"
    } else {
        "min"
    };
    let o = Obj::from_value(operand, opath)?;
    o.only(&["key", field])?;
    let key = o.required_string("key")?;
    let bound = o
        .float(field)?
        .ok_or_else(|| PolicyError::MissingField { path: o.sub(field) })?;
    Ok(match operator {
        "predicate_gte" => PredicateExpr::PredicateGte { key, min: bound },
        "confidence_gte" => PredicateExpr::ConfidenceGte { key, min: bound },
        "predicate_lte" => PredicateExpr::PredicateLte { key, max: bound },
        "score_lte" => PredicateExpr::ScoreLte { key, max: bound },
        _ => PredicateExpr::ScoreGte { key, min: bound },
    })
}

fn parse_choice_predicate(
    operand: &FrontmatterValue,
    opath: String,
) -> Result<PredicateExpr, PolicyError> {
    let o = Obj::from_value(operand, opath)?;
    o.only(&["key", "allowed"])?;
    Ok(PredicateExpr::ChoiceIn {
        key: o.required_string("key")?,
        allowed: o
            .strings("allowed")?
            .ok_or_else(|| PolicyError::MissingField {
                path: o.sub("allowed"),
            })?,
    })
}

fn parse_logical_predicate(
    operator: &str,
    operand: &FrontmatterValue,
    opath: &str,
    depth: usize,
) -> Result<PredicateExpr, PolicyError> {
    let FrontmatterValue::Seq(items) = operand else {
        return Err(PolicyError::WrongType {
            path: opath.to_owned(),
            expected: "a list of predicates",
        });
    };
    let parsed = items
        .iter()
        .enumerate()
        .map(|(i, item)| parse_predicate(item, &format!("{opath}[{i}]"), depth + 1))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(if operator == "and" {
        PredicateExpr::And(parsed)
    } else {
        PredicateExpr::Or(parsed)
    })
}

fn parse_target(raw: &str) -> Target {
    match raw {
        "ready" => Target::Ready,
        "hold" => Target::Hold,
        "skip" => Target::Skip,
        stage => Target::Stage(stage.to_owned()),
    }
}

fn parse_transition(obj: &Obj<'_>) -> Result<StageTransition, PolicyError> {
    obj.only(&["on_pass", "on_fail", "on_skip"])?;
    let mut transition = StageTransition::default();
    if let Some(v) = obj.string("on_pass")? {
        transition.on_pass = parse_target(&v);
    }
    if let Some(v) = obj.string("on_fail")? {
        transition.on_fail = parse_target(&v);
    }
    if let Some(v) = obj.string("on_skip")? {
        transition.on_skip = parse_target(&v);
    }
    Ok(transition)
}

fn parse_hygiene(obj: &Obj<'_>) -> Result<HygienePolicy, PolicyError> {
    obj.only(&[
        "cognitive",
        "half_life_days",
        "reinforcement_multiplier",
        "grace_days",
        "aging_below",
        "stale_below",
    ])?;
    let mut policy = HygienePolicy::default();
    if let Some(c) = obj.obj("cognitive")? {
        parse_cognitive_thresholds(&c, &mut policy)?;
    }
    if let Some(h) = obj.obj("half_life_days")? {
        policy.half_life_days = h
            .entries()
            .map(|(class, value)| Ok((class.clone(), number(value, &h.sub(class))?)))
            .collect::<Result<_, PolicyError>>()?;
    }
    if let Some(v) = obj.float("reinforcement_multiplier")? {
        policy.reinforcement_multiplier = v;
    }
    if let Some(v) = obj.float("grace_days")? {
        policy.grace_days = v;
    }
    if let Some(v) = obj.float("aging_below")? {
        policy.aging_below = v;
    }
    if let Some(v) = obj.float("stale_below")? {
        policy.stale_below = v;
    }
    Ok(policy)
}

fn parse_cognitive_thresholds(c: &Obj<'_>, policy: &mut HygienePolicy) -> Result<(), PolicyError> {
    c.only(&[
        "biased_dominant_share",
        "biased_max_entropy",
        "focused_max_modularity",
        "dispersed_min_modularity",
        "min_nodes",
        "max_targets_per_action",
    ])?;
    if let Some(v) = c.float("biased_dominant_share")? {
        policy.cognitive.biased_dominant_share = v;
    }
    if let Some(v) = c.float("biased_max_entropy")? {
        policy.cognitive.biased_max_entropy = v;
    }
    if let Some(v) = c.float("focused_max_modularity")? {
        policy.cognitive.focused_max_modularity = v;
    }
    if let Some(v) = c.float("dispersed_min_modularity")? {
        policy.cognitive.dispersed_min_modularity = v;
    }
    if let Some(v) = c.uint("min_nodes")? {
        policy.cognitive.min_nodes = to_usize(v, &c.sub("min_nodes"))?;
    }
    if let Some(v) = c.uint("max_targets_per_action")? {
        policy.cognitive.max_targets_per_action = to_usize(v, &c.sub("max_targets_per_action"))?;
    }
    Ok(())
}

fn parse_provider(obj: &Obj<'_>) -> Result<ProviderRef, PolicyError> {
    obj.only(&[
        "kind",
        "endpoint_ref",
        "model",
        "api_key_env",
        "input_price_per_mtok",
        "output_price_per_mtok",
    ])?;
    Ok(ProviderRef {
        kind: obj.required_string("kind")?,
        endpoint_ref: obj.required_string("endpoint_ref")?,
        model: obj.required_string("model")?,
        api_key_env: obj.string("api_key_env")?,
        input_price_per_mtok: obj.float("input_price_per_mtok")?,
        output_price_per_mtok: obj.float("output_price_per_mtok")?,
    })
}

fn parse_providers(obj: &Obj<'_>) -> Result<ProvidersPolicy, PolicyError> {
    obj.only(&["local", "cloud", "judge", "judge_secondary"])?;
    Ok(ProvidersPolicy {
        local: obj.obj("local")?.map(|o| parse_provider(&o)).transpose()?,
        cloud: obj.obj("cloud")?.map(|o| parse_provider(&o)).transpose()?,
        judge: obj.obj("judge")?.map(|o| parse_provider(&o)).transpose()?,
        judge_secondary: obj
            .obj("judge_secondary")?
            .map(|o| parse_provider(&o))
            .transpose()?,
    })
}
