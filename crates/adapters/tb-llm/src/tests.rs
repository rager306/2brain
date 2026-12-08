//! Offline test matrix: an in-process `hyper 1` mock server on `127.0.0.1:0`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tb_app::llm_port::{
    BatchItem, BatchState, DecisionChoice, DecisionQuestion, DecisionRequest, EgressClass,
    GenerationRequest, LlmBatchPort, LlmDecisionPort, LlmError, LlmGenerationPort, PayloadClass,
    ScoreLevel,
};
use tokio::net::TcpListener;

use crate::anthropic::{ANTHROPIC_VERSION, AnthropicBackend, AnthropicClient, extract_json_object};
use crate::egress::{CloudEndpoint, EgressTarget, LoopbackEndpoint, RedactedSecret};
use crate::http_client::{FilePart, HttpClient, HttpRequest, RetryPolicy, multipart_body};
use crate::openai::{GenerationApi, OpenAiBackend, OpenAiClient, build_batch_jsonl};

#[derive(Clone, Debug)]
struct Captured {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Captured {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("captured body is JSON")
    }
}

struct Reply {
    status: u16,
    body: String,
}

fn ok(body: Value) -> Reply {
    Reply {
        status: 200,
        body: body.to_string(),
    }
}

struct Mock {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<Captured>>>,
}

impl Mock {
    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
    fn cloud(&self) -> CloudEndpoint {
        CloudEndpoint::from_test_http(&self.base()).unwrap()
    }
    fn loopback(&self) -> LoopbackEndpoint {
        LoopbackEndpoint::parse(&self.base()).unwrap()
    }
    fn calls(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }
}

async fn spawn_mock<F>(handler: F) -> Mock
where
    F: Fn(usize, &Captured) -> Reply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let log = Arc::clone(&captured);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let handler = Arc::clone(&handler);
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let handler = Arc::clone(&handler);
                    let log = Arc::clone(&log);
                    async move {
                        let (parts, body) = req.into_parts();
                        let body = body.collect().await.unwrap().to_bytes().to_vec();
                        let cap = Captured {
                            method: parts.method.to_string(),
                            path: parts.uri.path().to_string(),
                            headers: parts
                                .headers
                                .iter()
                                .map(|(k, v)| {
                                    (k.to_string(), v.to_str().unwrap_or("<bin>").to_string())
                                })
                                .collect(),
                            body,
                        };
                        let index = {
                            let mut guard = log.lock().unwrap();
                            guard.push(cap.clone());
                            guard.len() - 1
                        };
                        let reply = handler(index, &cap);
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(reply.status)
                                .body(Full::new(Bytes::from(reply.body)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Mock { addr, captured }
}

fn fast_client() -> HttpClient {
    HttpClient::with_policy(RetryPolicy {
        max_retries: 3,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(4),
        request_timeout: Duration::from_secs(5),
        max_response_bytes: 1024 * 1024,
    })
    .unwrap()
}

fn secret() -> RedactedSecret {
    RedactedSecret::new("sk-test-SECRET-1234").unwrap()
}

fn gen_req(payload: PayloadClass) -> GenerationRequest {
    GenerationRequest {
        model: "m-1".into(),
        system: Some("be terse".into()),
        user: "hello".into(),
        max_output_tokens: 64,
        json_output: true,
        payload,
    }
}

fn decision_req() -> DecisionRequest {
    DecisionRequest {
        model: "gpt-6-luna".into(),
        input: "I was charged twice.".into(),
        media: Vec::new(),
        payload: PayloadClass::CloudEligible,
        questions: vec![
            DecisionQuestion::Predicate {
                name: "damaged".into(),
                instructions: "Is an item damaged?".into(),
            },
            DecisionQuestion::Choice {
                name: "dept".into(),
                instructions: "Which department?".into(),
                choices: vec![
                    DecisionChoice {
                        value: "billing".into(),
                        description: "Payments".into(),
                    },
                    DecisionChoice {
                        value: "tech".into(),
                        description: "Product problems".into(),
                    },
                ],
            },
            DecisionQuestion::Score {
                name: "severity".into(),
                instructions: "Rate severity".into(),
                levels: vec![
                    ScoreLevel {
                        label: "minor".into(),
                        description: "cosmetic".into(),
                    },
                    ScoreLevel {
                        label: "moderate".into(),
                        description: String::new(),
                    },
                    ScoreLevel {
                        label: "critical".into(),
                        description: "blocker".into(),
                    },
                ],
            },
        ],
    }
}

fn decision_reply() -> Value {
    json!({
        "model": "gpt-6-luna",
        "answers": [
            {"type": "predicate", "name": "damaged", "probability": 0.05},
            {"type": "choice", "name": "dept", "choice": "billing", "confidence": 0.93,
             "probabilities": [{"value": "billing", "probability": 0.95},
                               {"value": "tech", "probability": 0.05}]},
            {"type": "score", "name": "severity", "score": 1.25, "confidence": 0.8,
             "probabilities": [{"value": 0, "probability": 0.1},
                               {"value": 1, "probability": 0.55},
                               {"value": 2, "probability": 0.35}]}
        ],
        "usage": {"input_tokens": 42, "output_tokens": 0, "total_tokens": 42}
    })
}

fn chat_reply(text: &str) -> Value {
    json!({
        "model": "m-1",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": text}}],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10}
    })
}

// ---------------------------------------------------------------- decisions

#[tokio::test]
async fn decisions_roundtrip_parses_predicates_choices_and_scores() {
    let mock = spawn_mock(|_, _| ok(decision_reply())).await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let out = backend.decide(&decision_req()).await.unwrap();

    let calls = mock.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[0].path, "/v1/decisions");
    assert_eq!(
        calls[0].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-test-SECRET-1234")
    );
    let body = calls[0].json();
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["input"], "I was charged twice.");
    let qs = body["questions"].as_array().unwrap();
    assert_eq!(qs[0]["type"], "predicate");
    assert_eq!(
        qs[1]["choices"][1],
        json!({"value": "tech", "description": "Product problems"})
    );
    assert_eq!(
        qs[2]["levels"][0],
        json!({"label": "minor", "description": "cosmetic"})
    );
    assert_eq!(
        qs[2]["levels"][1],
        json!({"label": "moderate", "description": ""})
    );

    assert!(qs[2]["levels"][0].get("value").is_none());

    assert_eq!(out.model, "gpt-6-luna");
    assert_eq!(out.predicates.len(), 1);
    assert!((out.predicates[0].probability - 0.05).abs() < 1e-12);
    assert_eq!(out.choices[0].choice, "billing");
    assert_eq!(out.choices[0].probabilities.len(), 2);
    assert_eq!(out.choices[0].confidence, Some(0.93));
    assert!((out.scores[0].score - 1.25).abs() < 1e-12);
    assert_eq!(out.scores[0].probabilities, vec![0.1, 0.55, 0.35]);
    assert_eq!(out.usage.total_tokens, 42);
}

#[tokio::test]
async fn decisions_parse_is_fail_closed() {
    let cases = [
        // missing an answer
        json!({"answers": [{"type": "predicate", "name": "damaged", "probability": 0.5}]}),
        // unknown name
        {
            let mut v = decision_reply();
            v["answers"][0]["name"] = json!("ghost");
            v
        },
        // probability out of range
        {
            let mut v = decision_reply();
            v["answers"][0]["probability"] = json!(1.5);
            v
        },
        // choice not offered
        {
            let mut v = decision_reply();
            v["answers"][1]["choice"] = json!("legal");
            v
        },
        // score above the top level
        {
            let mut v = decision_reply();
            v["answers"][2]["score"] = json!(2.5);
            v
        },
        // kind mismatch
        {
            let mut v = decision_reply();
            v["answers"][0]["type"] = json!("score");
            v
        },
        // duplicate answer
        {
            let mut v = decision_reply();
            let first = v["answers"][0].clone();
            v["answers"].as_array_mut().unwrap().push(first);
            v
        },
    ];
    for reply in cases {
        let mock = spawn_mock(move |_, _| ok(reply.clone())).await;
        let backend = OpenAiBackend::new(
            OpenAiClient::new(fast_client()),
            mock.cloud(),
            Some(secret()),
            GenerationApi::ChatCompletions,
        );
        let err = backend.decide(&decision_req()).await.unwrap_err();
        assert!(matches!(err, LlmError::Parse(_)), "got {err:?}");
    }
}

#[tokio::test]
async fn invalid_decision_request_never_hits_the_network() {
    let mock = spawn_mock(|_, _| ok(decision_reply())).await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let mut req = decision_req();
    req.questions.clear();
    assert!(matches!(
        backend.decide(&req).await,
        Err(LlmError::PolicyViolation(_))
    ));
    assert!(mock.calls().is_empty());
}

// --------------------------------------------------------------- generation

#[tokio::test]
async fn chat_completions_roundtrip_cloud_and_loopback_dialects() {
    let mock = spawn_mock(|_, _| ok(chat_reply("{\"a\":1}"))).await;
    let client = OpenAiClient::new(fast_client());

    let cloud = OpenAiBackend::new(
        client.clone(),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let res = cloud
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap();
    assert_eq!(res.text, "{\"a\":1}");
    assert_eq!(res.finish_reason.as_deref(), Some("stop"));
    assert_eq!(res.usage.total_tokens, 10);

    let local = OpenAiBackend::new(
        client,
        mock.loopback(),
        None,
        GenerationApi::ChatCompletions,
    );
    local
        .generate(&gen_req(PayloadClass::LocalOnly))
        .await
        .unwrap();

    let calls = mock.calls();
    assert_eq!(calls[0].path, "/v1/chat/completions");
    let b0 = calls[0].json();
    assert_eq!(
        b0["messages"][0],
        json!({"role": "system", "content": "be terse"})
    );
    assert_eq!(
        b0["messages"][1],
        json!({"role": "user", "content": "hello"})
    );
    assert_eq!(b0["max_completion_tokens"], 64);
    assert_eq!(b0["response_format"], json!({"type": "json_object"}));
    let b1 = calls[1].json();
    assert_eq!(b1["max_tokens"], 64);
    assert!(b1.get("max_completion_tokens").is_none());
    assert!(!calls[1].headers.contains_key("authorization"));
}

#[tokio::test]
async fn responses_roundtrip() {
    let reply = json!({
        "model": "m-1", "status": "completed",
        "output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "content": [{"type": "output_text", "text": "hi "},
                                            {"type": "output_text", "text": "there"}]}
        ],
        "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7}
    });
    let mock = spawn_mock(move |_, _| ok(reply.clone())).await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::Responses,
    );
    let res = backend
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap();
    assert_eq!(res.text, "hi there");
    assert_eq!(res.usage.input_tokens, 5);
    let call = &mock.calls()[0];
    assert_eq!(call.path, "/v1/responses");
    let body = call.json();
    assert_eq!(body["instructions"], "be terse");
    assert_eq!(body["input"], "hello");
    assert_eq!(body["max_output_tokens"], 64);
    assert_eq!(body["text"]["format"]["type"], "json_object");
}

#[tokio::test]
async fn anthropic_messages_headers_and_payload() {
    let reply = json!({
        "model": "claude-x", "stop_reason": "end_turn",
        "content": [{"type": "text", "text": "```json\n{\"k\": 2}\n```"}],
        "usage": {"input_tokens": 11, "output_tokens": 4}
    });
    let mock = spawn_mock(move |_, _| ok(reply.clone())).await;
    let backend = AnthropicBackend::new(
        AnthropicClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
    );
    let res = backend
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap();
    assert_eq!(res.finish_reason.as_deref(), Some("end_turn"));
    assert_eq!(res.usage.total_tokens, 15);
    assert_eq!(extract_json_object(&res.text).unwrap(), json!({"k": 2}));

    let call = &mock.calls()[0];
    assert_eq!(call.path, "/v1/messages");
    assert_eq!(
        call.headers.get("x-api-key").map(String::as_str),
        Some("sk-test-SECRET-1234")
    );
    assert_eq!(
        call.headers.get("anthropic-version").map(String::as_str),
        Some(ANTHROPIC_VERSION)
    );
    assert!(!call.headers.contains_key("authorization"));
    let body = call.json();
    assert_eq!(body["max_tokens"], 64);
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "hello"}])
    );
    assert!(body["system"].as_str().unwrap().starts_with("be terse"));
    assert!(body["system"].as_str().unwrap().contains("JSON object"));
}

#[test]
fn json_extraction_handles_prose_and_rejects_garbage() {
    assert_eq!(extract_json_object(" {\"a\":1} ").unwrap(), json!({"a": 1}));
    assert_eq!(
        extract_json_object("Sure! Here: {\"a\": {\"b\": 2}} done.").unwrap(),
        json!({"a": {"b": 2}})
    );
    assert!(extract_json_object("no json here").is_err());
    assert!(extract_json_object("} {").is_err());
}

// ------------------------------------------------------------------- batch

#[tokio::test]
async fn files_multipart_and_batch_roundtrip() {
    let output = format!(
        "{}\n\n{}\n",
        json!({"custom_id": "a", "error": null,
               "response": {"status_code": 200, "body": chat_reply("alpha")}}),
        json!({"custom_id": "b", "error": null,
               "response": {"status_code": 429, "body": {"error": {"message": "slow down"}}}}),
    );
    let mock = spawn_mock(
        move |_, cap| match (cap.method.as_str(), cap.path.as_str()) {
            ("POST", "/v1/files") => ok(json!({"id": "file-in1", "object": "file"})),
            ("POST", "/v1/batches") => ok(json!({"id": "batch_9", "status": "validating",
            "request_counts": {"total": 2, "completed": 0, "failed": 0}})),
            ("GET", "/v1/batches/batch_9") => ok(json!({"id": "batch_9", "status": "completed",
            "output_file_id": "file-out1", "error_file_id": null,
            "request_counts": {"total": 2, "completed": 1, "failed": 1}})),
            ("GET", "/v1/files/file-out1/content") => Reply {
                status: 200,
                body: output.clone(),
            },
            _ => Reply {
                status: 404,
                body: "nope".into(),
            },
        },
    )
    .await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let items = vec![
        BatchItem {
            custom_id: "a".into(),
            request: gen_req(PayloadClass::CloudEligible),
        },
        BatchItem {
            custom_id: "b".into(),
            request: gen_req(PayloadClass::CloudEligible),
        },
    ];
    let status = backend.submit(&items).await.unwrap();
    assert_eq!(status.id, "batch_9");
    assert_eq!(status.state, BatchState::Validating);
    assert_eq!(status.total, 2);

    let polled = backend.status("batch_9").await.unwrap();
    assert!(polled.state.is_terminal());
    assert_eq!(polled.output_file_id.as_deref(), Some("file-out1"));
    assert_eq!((polled.completed, polled.failed), (1, 1));

    let lines = backend.results("file-out1").await.unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].result.as_ref().unwrap().text, "alpha");
    assert!(lines[1].result.as_ref().unwrap_err().contains("slow down"));

    let calls = mock.calls();
    let upload = &calls[0];
    let ctype = upload.headers.get("content-type").unwrap();
    let boundary = ctype
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let text = String::from_utf8(upload.body.clone()).unwrap();
    assert!(text.contains("name=\"purpose\"\r\n\r\nbatch\r\n"));
    assert!(text.contains("name=\"file\"; filename=\"batch.jsonl\""));
    assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
    let first_line = text
        .lines()
        .find(|l| l.starts_with('{') && l.contains("\"custom_id\":\"a\""))
        .expect("jsonl line in multipart body");
    let line: Value = serde_json::from_str(first_line).unwrap();
    assert_eq!(line["url"], "/v1/chat/completions");
    assert_eq!(line["method"], "POST");
    assert_eq!(line["body"]["model"], "m-1");
    assert_eq!(
        calls[1].json(),
        json!({"input_file_id": "file-in1", "endpoint": "/v1/chat/completions",
               "completion_window": "24h"})
    );
}

#[test]
fn batch_jsonl_and_ids_are_validated() {
    let item = |id: &str, payload| BatchItem {
        custom_id: id.into(),
        request: gen_req(payload),
    };
    assert!(build_batch_jsonl(&[], EgressClass::Cloud, GenerationApi::ChatCompletions).is_err());
    assert!(
        build_batch_jsonl(
            &[
                item("a", PayloadClass::CloudEligible),
                item("a", PayloadClass::CloudEligible)
            ],
            EgressClass::Cloud,
            GenerationApi::ChatCompletions
        )
        .is_err()
    );
    assert!(
        build_batch_jsonl(
            &[item("", PayloadClass::CloudEligible)],
            EgressClass::Cloud,
            GenerationApi::ChatCompletions
        )
        .is_err()
    );
    assert!(matches!(
        build_batch_jsonl(
            &[item("a", PayloadClass::LocalOnly)],
            EgressClass::Cloud,
            GenerationApi::ChatCompletions
        ),
        Err(LlmError::PolicyViolation(_))
    ));
    assert!(
        build_batch_jsonl(
            &[item("a", PayloadClass::LocalOnly)],
            EgressClass::Loopback,
            GenerationApi::Responses
        )
        .is_ok()
    );
}

#[tokio::test]
async fn batch_ids_cannot_inject_path_segments() {
    let mock = spawn_mock(|_, _| ok(json!({}))).await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    for bad in ["../files", "a/b", "", "id?x=1", "a.b"] {
        assert!(matches!(
            backend.status(bad).await,
            Err(LlmError::PolicyViolation(_))
        ));
        assert!(matches!(
            backend.results(bad).await,
            Err(LlmError::PolicyViolation(_))
        ));
    }
    assert!(mock.calls().is_empty());
}

#[tokio::test]
async fn malformed_batch_result_line_fails_closed() {
    let mock = spawn_mock(|_, _| Reply {
        status: 200,
        body: "{\"custom_id\":\"a\"}\nnot json\n".into(),
    })
    .await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    assert!(matches!(
        backend.results("file-1").await,
        Err(LlmError::Parse(_))
    ));
}

#[test]
fn multipart_avoids_boundary_collisions_and_header_injection() {
    let clash = b"------2brain-llm-00000000 in the data";
    let (ctype, body) = multipart_body(
        &[("purpose", "batch")],
        &FilePart {
            field: "file",
            filename: "x.jsonl",
            content_type: "application/jsonl",
            data: clash,
        },
    )
    .unwrap();
    assert!(
        !ctype.ends_with("00000000"),
        "boundary must skip the clash: {ctype}"
    );
    assert!(body.windows(clash.len()).any(|w| w == clash));
    assert!(
        multipart_body(
            &[("pur\r\npose", "x")],
            &FilePart {
                field: "file",
                filename: "x",
                content_type: "text/plain",
                data: b"",
            },
        )
        .is_err()
    );
}

// ------------------------------------------------------------- retry policy

#[tokio::test]
async fn retries_502_then_429_then_succeeds() {
    let mock = spawn_mock(|i, _| match i {
        0 => Reply {
            status: 502,
            body: "bad gateway".into(),
        },
        1 => Reply {
            status: 429,
            body: "rate limited".into(),
        },
        _ => ok(chat_reply("finally")),
    })
    .await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let res = backend
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap();
    assert_eq!(res.text, "finally");
    assert_eq!(mock.calls().len(), 3);
}

#[tokio::test]
async fn exhausted_retries_report_retryable_error() {
    let mock = spawn_mock(|_, _| Reply {
        status: 503,
        body: "overloaded".into(),
    })
    .await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let err = backend
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap_err();
    assert!(
        matches!(err, LlmError::RetryableHttp { status: 503, .. }),
        "got {err:?}"
    );
    assert_eq!(mock.calls().len(), 4, "1 attempt + 3 retries");
}

#[tokio::test]
async fn client_errors_fail_closed_without_retry() {
    for status in [400u16, 401, 403, 404, 422, 302] {
        let mock = spawn_mock(move |_, _| Reply {
            status,
            body: "denied".into(),
        })
        .await;
        let backend = OpenAiBackend::new(
            OpenAiClient::new(fast_client()),
            mock.cloud(),
            Some(secret()),
            GenerationApi::ChatCompletions,
        );
        let err = backend
            .generate(&gen_req(PayloadClass::CloudEligible))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, LlmError::NonRetryableHttp { status: s, .. } if *s == status),
            "status {status}: {err:?}"
        );
        assert_eq!(mock.calls().len(), 1, "status {status} must not be retried");
    }
}

#[tokio::test]
async fn error_snippets_are_bounded_and_scrubbed_of_secrets() {
    let echo = format!(
        "Incorrect API key provided: sk-test-SECRET-1234. {}",
        "x".repeat(5000)
    );
    let mock = spawn_mock(move |_, _| Reply {
        status: 401,
        body: echo.clone(),
    })
    .await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let err = backend
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap_err();
    let LlmError::NonRetryableHttp { message, .. } = &err else {
        panic!("unexpected {err:?}");
    };
    assert!(message.len() <= 512, "snippet is {} bytes", message.len());
    assert!(message.contains("<redacted>"));
    assert!(!format!("{err} {err:?}").contains("SECRET-1234"));
}

#[tokio::test]
async fn oversized_success_body_is_rejected() {
    let mock = spawn_mock(|_, _| Reply {
        status: 200,
        body: "y".repeat(2 * 1024 * 1024),
    })
    .await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let err = backend
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Parse(_)), "got {err:?}");
}

#[tokio::test]
async fn transport_failure_is_retried_then_reported() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener); // nothing listens: connection refused
    let client = OpenAiClient::new(fast_client());
    let endpoint = CloudEndpoint::from_test_http(&format!("http://{addr}")).unwrap();
    let backend = OpenAiBackend::new(
        client,
        endpoint,
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let err = backend
        .generate(&gen_req(PayloadClass::CloudEligible))
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Transport(_)), "got {err:?}");
}

#[test]
fn backoff_is_deterministic_and_capped() {
    let p = RetryPolicy {
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(700),
        ..RetryPolicy::default()
    };
    let delays: Vec<_> = (0..5).map(|i| p.backoff(i).as_millis()).collect();
    assert_eq!(delays, vec![100, 200, 400, 700, 700]);
    assert_eq!(p.backoff(u32::MAX), Duration::from_millis(700));
}

#[tokio::test]
async fn https_only_connector_refuses_unreachable_tls_without_downgrade() {
    // A TLS handshake against a plain-HTTP mock must fail, never fall back to http.
    let mock = spawn_mock(|_, _| ok(chat_reply("leak"))).await;
    let client = fast_client();
    let req = HttpRequest::get(format!("https://{}/v1/models", mock.addr));
    let err = client.send(&req).await.unwrap_err();
    assert!(matches!(err, LlmError::Transport(_)), "got {err:?}");
    assert!(mock.calls().iter().all(|c| c.path != "/v1/models"));
}

// ------------------------------------------------------------ egress policy

#[tokio::test]
async fn cloud_endpoint_refuses_local_only_payload_and_missing_key() {
    let mock = spawn_mock(|_, _| ok(chat_reply("x"))).await;
    let client = OpenAiClient::new(fast_client());
    let with_key = OpenAiBackend::new(
        client.clone(),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    assert!(matches!(
        with_key.generate(&gen_req(PayloadClass::LocalOnly)).await,
        Err(LlmError::PolicyViolation(_))
    ));
    let no_key = OpenAiBackend::new(client, mock.cloud(), None, GenerationApi::ChatCompletions);
    assert!(matches!(
        no_key.generate(&gen_req(PayloadClass::CloudEligible)).await,
        Err(LlmError::PolicyViolation(_))
    ));
    let anthropic = AnthropicBackend::new(AnthropicClient::new(fast_client()), mock.cloud(), None);
    assert!(matches!(
        anthropic
            .generate(&gen_req(PayloadClass::CloudEligible))
            .await,
        Err(LlmError::PolicyViolation(_))
    ));
    assert!(
        mock.calls().is_empty(),
        "no byte may leave on a policy violation"
    );
    assert_eq!(with_key.egress_class(), EgressClass::Cloud);
}

#[test]
fn loopback_endpoint_accepts_only_loopback_hosts() {
    for ok in [
        "http://127.0.0.1:8080",
        "http://127.0.0.1",
        "http://[::1]:11434",
        "http://localhost:8000/v1",
        "http://LOCALHOST:8000",
    ] {
        assert!(LoopbackEndpoint::parse(ok).is_ok(), "{ok} must be accepted");
    }
    for bad in [
        "http://api.openai.com",
        "https://api.openai.com",
        "http://192.168.1.10:8080",
        "http://10.0.0.1",
        "http://8.8.8.8",
        "http://127.0.0.2:8080",
        "http://localhost.evil.com",
        "http://127.0.0.1@evil.com",
        "http://evil.com#@127.0.0.1",
        "https://127.0.0.1:8443",
        "ftp://127.0.0.1",
        "127.0.0.1:8080",
        "",
    ] {
        assert!(
            LoopbackEndpoint::parse(bad).is_err(),
            "{bad} must be rejected"
        );
    }
}

#[test]
fn cloud_endpoint_requires_https_and_normalizes_v1_suffix() {
    for bad in [
        "http://api.openai.com",
        "http://127.0.0.1:1",
        "api.openai.com",
        "ftp://x",
        "",
    ] {
        assert!(CloudEndpoint::parse(bad).is_err(), "{bad} must be rejected");
    }
    assert!(CloudEndpoint::parse("https://user:pw@api.openai.com").is_err());
    assert!(CloudEndpoint::parse("https://api.openai.com?x=1").is_err());
    let plain = CloudEndpoint::parse("https://api.openai.com").unwrap();
    let with_v1 = CloudEndpoint::parse("https://api.openai.com/v1/").unwrap();
    assert_eq!(
        plain.url("/v1/decisions"),
        "https://api.openai.com/v1/decisions"
    );
    assert_eq!(with_v1.url("/v1/decisions"), plain.url("/v1/decisions"));
    let proxied = CloudEndpoint::parse("https://gw.example.com:8443/openai").unwrap();
    assert_eq!(
        proxied.url("/v1/responses"),
        "https://gw.example.com:8443/openai/v1/responses"
    );
    assert!(!plain.is_plain_http());
    assert!(CloudEndpoint::from_test_http("http://10.0.0.1:80").is_err());
}

// ------------------------------------------------------------------- secret

#[test]
fn secret_never_leaks_through_debug_or_display() {
    let s = secret();
    assert_eq!(format!("{s}"), "<redacted>");
    let dbg = format!("{s:?} {:#?}", Some(&s));
    assert!(!dbg.contains("SECRET"), "{dbg}");
    assert!(dbg.contains("<redacted>"));
    let req = HttpRequest::get("http://127.0.0.1/x".into()).bearer(&s);
    assert!(!format!("{req:?}").contains("SECRET"));
    assert!(RedactedSecret::new("").is_err());
    assert!(RedactedSecret::new("two words").is_err());
    assert!(RedactedSecret::new("a\nb").is_err());
}

#[test]
fn secret_file_is_read_via_nofollow_with_hygiene_checks() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let p = dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    };

    let good = write("good", b"sk-file-key\n");
    let s = RedactedSecret::from_file_nofollow(&good).unwrap();
    assert_eq!(s.expose(), "sk-file-key");
    let crlf = write("crlf", b"sk-file-key\r\n");
    assert_eq!(
        RedactedSecret::from_file_nofollow(&crlf).unwrap().expose(),
        "sk-file-key"
    );
    let bare = write("bare", b"sk-file-key");
    assert_eq!(
        RedactedSecret::from_file_nofollow(&bare).unwrap().expose(),
        "sk-file-key"
    );

    let link = dir.path().join("link");
    symlink(&good, &link).unwrap();
    assert!(
        RedactedSecret::from_file_nofollow(&link).is_err(),
        "symlink must be refused"
    );
    let dangling = dir.path().join("dangling");
    symlink(dir.path().join("missing"), &dangling).unwrap();
    assert!(RedactedSecret::from_file_nofollow(&dangling).is_err());

    assert!(RedactedSecret::from_file_nofollow(&write("empty", b"")).is_err());
    assert!(RedactedSecret::from_file_nofollow(&write("nl", b"\n")).is_err());
    assert!(RedactedSecret::from_file_nofollow(&write("multi", b"key1\nkey2\n")).is_err());
    assert!(RedactedSecret::from_file_nofollow(&write("space", b"key 1\n")).is_err());
    assert!(RedactedSecret::from_file_nofollow(&write("bin", &[0xff, 0xfe, 0x0a])).is_err());
    let big = write("big", &vec![b'a'; 5000]);
    assert!(RedactedSecret::from_file_nofollow(&big).is_err());
    assert!(
        RedactedSecret::from_file_nofollow(dir.path()).is_err(),
        "directory refused"
    );
    assert!(RedactedSecret::from_file_nofollow(&dir.path().join("absent")).is_err());
}

#[tokio::test]
async fn score_probabilities_fall_back_to_label_when_value_is_absent() {
    let mut reply = decision_reply();
    reply["answers"][2]["probabilities"] = json!([
        {"label": "minor", "probability": 0.2},
        {"label": "moderate", "probability": 0.3},
        {"value": 2, "label": "critical", "probability": 0.5}
    ]);
    let mock = spawn_mock(move |_, _| ok(reply.clone())).await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    let out = backend.decide(&decision_req()).await.unwrap();
    assert_eq!(out.scores[0].probabilities, vec![0.2, 0.3, 0.5]);

    let mut bad = decision_reply();
    bad["answers"][2]["probabilities"] = json!([{"label": "unknown", "probability": 0.2}]);
    let mock = spawn_mock(move |_, _| ok(bad.clone())).await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    assert!(matches!(
        backend.decide(&decision_req()).await,
        Err(LlmError::Parse(_))
    ));
}

#[tokio::test]
async fn batch_roundtrip_over_responses_endpoint() {
    let responses_obj = json!({
        "model": "astra", "status": "completed", "output_text": "from responses",
        "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}
    });
    let output = format!(
        "{}\n",
        json!({"custom_id": "r1", "error": null,
               "response": {"status_code": 200, "body": responses_obj}})
    );
    let mock = spawn_mock(
        move |_, cap| match (cap.method.as_str(), cap.path.as_str()) {
            ("POST", "/v1/files") => ok(json!({"id": "file-in2"})),
            ("POST", "/v1/batches") => ok(json!({"id": "batch_r", "status": "in_progress"})),
            ("GET", "/v1/files/file-out2/content") => Reply {
                status: 200,
                body: output.clone(),
            },
            _ => Reply {
                status: 404,
                body: "nope".into(),
            },
        },
    )
    .await;
    let backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::Responses,
    );
    let items = vec![BatchItem {
        custom_id: "r1".into(),
        request: gen_req(PayloadClass::CloudEligible),
    }];
    let status = backend.submit(&items).await.unwrap();
    assert_eq!(status.state, BatchState::InProgress);
    let lines = backend.results("file-out2").await.unwrap();
    let res = lines[0].result.as_ref().unwrap();
    assert_eq!(res.text, "from responses");
    assert_eq!(res.usage.total_tokens, 4);

    let calls = mock.calls();
    let text = String::from_utf8(calls[0].body.clone()).unwrap();
    let line: Value = serde_json::from_str(
        text.lines()
            .find(|l| l.starts_with('{') && l.contains("\"custom_id\":\"r1\""))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(line["url"], "/v1/responses");
    assert_eq!(line["body"]["input"], "hello");
    assert_eq!(line["body"]["instructions"], "be terse");
    assert!(line["body"].get("messages").is_none());
    assert_eq!(
        calls[1].json(),
        json!({"input_file_id": "file-in2", "endpoint": "/v1/responses",
               "completion_window": "24h"})
    );
}

#[tokio::test]
async fn dlp_typestates_enforce_egress_boundaries_end_to_end() {
    use tb_gardener::{ClassifiedNote, DlpEngine, DlpPolicy, GardenerPolicy};

    let dlp_policy = DlpPolicy {
        tier1_phrases: vec!["TOP_SECRET".into()],
        tier2_phrases: vec!["INTERNAL_ONLY".into()],
        ..Default::default()
    };
    let full_policy = GardenerPolicy {
        dlp: dlp_policy,
        ..Default::default()
    };
    let engine = DlpEngine::compile(&full_policy.dlp).expect("valid dlp policy");

    let blocked = engine.classify("notes/t1.md", "has TOP_SECRET data");
    assert!(matches!(blocked, ClassifiedNote::HardBlocked { .. }));

    let local_note = engine.classify("notes/t2.md", "contains INTERNAL_ONLY details");
    let ClassifiedNote::LocalOnly(local_payload) = local_note else {
        panic!("expected LocalOnly");
    };
    let req_local = crate::generation_request_local(
        &local_payload,
        "local-qwen",
        None,
        local_payload.body(),
        64,
        false,
    );
    let mock = spawn_mock(|_, _| ok(chat_reply("ok"))).await;
    let cloud = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.cloud(),
        Some(secret()),
        GenerationApi::ChatCompletions,
    );
    assert!(matches!(
        cloud.generate(&req_local).await,
        Err(LlmError::PolicyViolation(_))
    ));
    assert!(
        mock.calls().is_empty(),
        "LocalOnly payload must never leave toward CloudEndpoint"
    );

    let loop_backend = OpenAiBackend::new(
        OpenAiClient::new(fast_client()),
        mock.loopback(),
        None,
        GenerationApi::ChatCompletions,
    );
    let res = loop_backend.generate(&req_local).await.unwrap();
    assert_eq!(res.text, "ok");

    let cloud_note = engine.classify("notes/public.md", "Rust typed graph note");
    let ClassifiedNote::CloudEligible(cloud_payload) = cloud_note else {
        panic!("expected CloudEligible");
    };
    let req_cloud =
        crate::decision_request_cloud(&cloud_payload, "gpt-6-luna", cloud_payload.body(), vec![]);
    assert_eq!(req_cloud.payload, PayloadClass::CloudEligible);
    let batch_item = crate::batch_item_cloud(
        "c1",
        &cloud_payload,
        "gpt-6.2-astra",
        None,
        cloud_payload.body(),
        128,
        true,
    );
    assert_eq!(batch_item.request.payload, PayloadClass::CloudEligible);
}
