//! Egress endpoints and secret hygiene.
//!
//! * [`CloudEndpoint`] — HTTPS only.
//! * [`LoopbackEndpoint`] — `http://` to `127.0.0.1`, `[::1]` or `localhost` only.
//! * [`RedactedSecret`] — never printed; key files are read through a single
//!   `openat(O_NOFOLLOW)` descriptor with an `fstat` regular-file check and a size cap.

use std::fmt;
use std::io::Read;
use std::path::Path;

use http::Uri;
use http::uri::Scheme;
use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
use tb_app::llm_port::{
    BatchItem, DecisionQuestion as PortDecisionQuestion, DecisionRequest, EgressClass,
    GenerationRequest, LlmError, MediaBlock, PayloadClass,
};
use tb_gardener::dlp::{CloudPayload, LocalPayload};

/// Maximum accepted key-file size in bytes.
pub const MAX_SECRET_FILE_BYTES: u64 = 4096;

/// An endpoint the adapter can send requests to.
pub trait EgressTarget: Send + Sync {
    /// Egress class used by [`EgressClass::admit`].
    fn class(&self) -> EgressClass;
    /// Absolute URL for `path` (which must start with `/`).
    fn url(&self, path: &str) -> String;
    /// `true` when the scheme is plain `http`.
    fn is_plain_http(&self) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Parts {
    https: bool,
    authority: String,
    base_path: String,
}

impl Parts {
    fn url(&self, path: &str) -> String {
        let scheme = if self.https { "https" } else { "http" };
        format!("{scheme}://{}{}{path}", self.authority, self.base_path)
    }
}

fn violation(msg: impl Into<String>) -> LlmError {
    LlmError::PolicyViolation(msg.into())
}

/// Parse `raw` into scheme/authority/base-path, rejecting userinfo, query and fragment.
/// A trailing `/v1` segment is dropped because adapter paths already start with `/v1/`.
fn parse_parts(raw: &str) -> Result<(Parts, String), LlmError> {
    if raw.contains('@') || raw.contains('?') || raw.contains('#') {
        return Err(violation(
            "endpoint must not contain userinfo, query or fragment",
        ));
    }
    let uri: Uri = raw
        .parse()
        .map_err(|e| violation(format!("invalid endpoint URL: {e}")))?;
    let scheme = uri
        .scheme()
        .cloned()
        .ok_or_else(|| violation("endpoint needs a scheme"))?;
    let https = if scheme == Scheme::HTTPS {
        true
    } else if scheme == Scheme::HTTP {
        false
    } else {
        return Err(violation("endpoint scheme must be http or https"));
    };
    let authority = uri
        .authority()
        .ok_or_else(|| violation("endpoint needs a host"))?;
    let host = authority.host().to_string();
    if host.is_empty() {
        return Err(violation("endpoint needs a host"));
    }
    let mut base_path = uri.path().trim_end_matches('/').to_string();
    if let Some(stripped) = base_path.strip_suffix("/v1") {
        base_path = stripped.to_string();
    }
    Ok((
        Parts {
            https,
            authority: authority.as_str().to_string(),
            base_path,
        },
        host,
    ))
}

/// Remote HTTPS provider endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudEndpoint(Parts);

impl CloudEndpoint {
    /// Accepts only `https://` URLs.
    pub fn parse(raw: &str) -> Result<Self, LlmError> {
        let (parts, _host) = parse_parts(raw)?;
        if !parts.https {
            return Err(violation("cloud endpoint must use https://"));
        }
        Ok(Self(parts))
    }

    /// Plain-`http://127.0.0.1` endpoint for in-process mock servers.
    #[cfg(test)]
    pub(crate) fn from_test_http(raw: &str) -> Result<Self, LlmError> {
        let (parts, host) = parse_parts(raw)?;
        if parts.https || host != "127.0.0.1" {
            return Err(violation("test endpoint must be http://127.0.0.1"));
        }
        Ok(Self(parts))
    }
}

impl EgressTarget for CloudEndpoint {
    fn class(&self) -> EgressClass {
        EgressClass::Cloud
    }
    fn url(&self, path: &str) -> String {
        self.0.url(path)
    }
    fn is_plain_http(&self) -> bool {
        !self.0.https
    }
}

/// Local OpenAI-compatible server (`llama-server`, vLLM, Ollama, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopbackEndpoint(Parts);

impl LoopbackEndpoint {
    /// Accepts only `http://` with host `127.0.0.1`, `[::1]` or `localhost`.
    pub fn parse(raw: &str) -> Result<Self, LlmError> {
        let (parts, host) = parse_parts(raw)?;
        if parts.https {
            return Err(violation("loopback endpoint must use http://"));
        }
        let host = host.to_ascii_lowercase();
        if !matches!(host.as_str(), "127.0.0.1" | "[::1]" | "localhost") {
            return Err(violation(
                "loopback endpoint host must be 127.0.0.1, [::1] or localhost",
            ));
        }
        Ok(Self(parts))
    }
}

impl EgressTarget for LoopbackEndpoint {
    fn class(&self) -> EgressClass {
        EgressClass::Loopback
    }
    fn url(&self, path: &str) -> String {
        self.0.url(path)
    }
    fn is_plain_http(&self) -> bool {
        true
    }
}

/// API key held in memory; `Debug`/`Display` print `<redacted>`.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    /// Wrap a header-safe, single-token secret.
    pub fn new(raw: impl Into<String>) -> Result<Self, LlmError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(violation("secret is empty"));
        }
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(violation(
                "secret contains whitespace or control characters",
            ));
        }
        Ok(Self(raw))
    }

    /// Read a key file through one `openat(O_RDONLY|O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK)`
    /// descriptor: symlinks and non-regular files are refused, size is capped, one
    /// trailing newline is trimmed, empty or multi-line content is rejected.
    pub fn from_file_nofollow(path: &Path) -> Result<Self, LlmError> {
        let fd = openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| violation(format!("cannot open secret file (symlinks refused): {e}")))?;
        let stat = fstat(&fd).map_err(|e| violation(format!("cannot stat secret file: {e}")))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(violation("secret file is not a regular file"));
        }
        let mut buf = Vec::new();
        std::fs::File::from(fd)
            .take(MAX_SECRET_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| violation(format!("cannot read secret file: {e}")))?;
        if buf.len() as u64 > MAX_SECRET_FILE_BYTES {
            return Err(violation("secret file exceeds size cap"));
        }
        let text =
            String::from_utf8(buf).map_err(|_| violation("secret file is not valid UTF-8"))?;
        let trimmed = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(&text);
        // `new` rejects empty and multi-line (whitespace/control) content.
        Self::new(trimmed)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedSecret(<redacted>)")
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Build a cloud-eligible decision request directly from a DLP-verified [`CloudPayload`].
#[must_use]
pub fn decision_request_cloud(
    _payload: &CloudPayload,
    model: impl Into<String>,
    input: impl Into<String>,
    questions: Vec<PortDecisionQuestion>,
) -> DecisionRequest {
    DecisionRequest {
        model: model.into(),
        input: input.into(),
        questions,
        media: Vec::new(),
        payload: PayloadClass::CloudEligible,
    }
}

/// Attach pre-validated multimodal blocks to an existing [`DecisionRequest`] created from
/// [`decision_request_cloud`] or [`decision_request_local`].
#[must_use]
pub fn attach_decision_media(mut req: DecisionRequest, media: Vec<MediaBlock>) -> DecisionRequest {
    req.media = media;
    req
}

/// Build a local-only decision request directly from a DLP [`LocalPayload`].
#[must_use]
pub fn decision_request_local(
    _payload: &LocalPayload,
    model: impl Into<String>,
    input: impl Into<String>,
    questions: Vec<PortDecisionQuestion>,
) -> DecisionRequest {
    DecisionRequest {
        model: model.into(),
        input: input.into(),
        questions,
        media: Vec::new(),
        payload: PayloadClass::LocalOnly,
    }
}

/// Build a cloud-eligible generation request directly from a DLP-verified [`CloudPayload`].
#[must_use]
pub fn generation_request_cloud(
    _payload: &CloudPayload,
    model: impl Into<String>,
    system: Option<String>,
    user: impl Into<String>,
    max_output_tokens: u32,
    json_output: bool,
) -> GenerationRequest {
    GenerationRequest {
        model: model.into(),
        system,
        user: user.into(),
        max_output_tokens,
        json_output,
        payload: PayloadClass::CloudEligible,
    }
}

/// Build a local-only generation request directly from a DLP [`LocalPayload`].
#[must_use]
pub fn generation_request_local(
    _payload: &LocalPayload,
    model: impl Into<String>,
    system: Option<String>,
    user: impl Into<String>,
    max_output_tokens: u32,
    json_output: bool,
) -> GenerationRequest {
    GenerationRequest {
        model: model.into(),
        system,
        user: user.into(),
        max_output_tokens,
        json_output,
        payload: PayloadClass::LocalOnly,
    }
}

/// Build a batch item directly from a DLP-verified [`CloudPayload`].
#[must_use]
pub fn batch_item_cloud(
    custom_id: impl Into<String>,
    payload: &CloudPayload,
    model: impl Into<String>,
    system: Option<String>,
    user: impl Into<String>,
    max_output_tokens: u32,
    json_output: bool,
) -> BatchItem {
    BatchItem {
        custom_id: custom_id.into(),
        request: generation_request_cloud(
            payload,
            model,
            system,
            user,
            max_output_tokens,
            json_output,
        ),
    }
}
