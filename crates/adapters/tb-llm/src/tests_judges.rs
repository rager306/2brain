//! Unit and mock-HTTP tests for `SystemOne` (`/v1/systemone`), `GeminiDecisions`
//! (`/v1beta/decisions`), RFC 4648 base64 encoding, multimodal media validation, and HTTP `529` retry.

use std::convert::Infallible;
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
    DecisionChoice, DecisionQuestion, DecisionRequest, LlmDecisionPort, LlmError, MediaBlock,
    MediaKind, MediaResolution, MediaSource, PayloadClass, ScoreLevel,
};
use tokio::net::TcpListener;

use crate::base64;
use crate::egress::{CloudEndpoint, LoopbackEndpoint, RedactedSecret};
use crate::gemini_decisions::{
    GeminiDecisionsBackend, GeminiDecisionsClient, gemini_decision_body,
    parse_gemini_decision_response,
};
use crate::http_client::{HttpClient, RetryPolicy};
use crate::systemone::{
    MAX_SYSTEMONE_IMAGES, MAX_SYSTEMONE_QUESTIONS, SystemOneBackend, SystemOneClient,
    parse_systemone_response, systemone_body,
};

#[derive(Clone)]
struct CapturedReq {
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

async fn spawn_judge_mock<F>(handler: F) -> (String, Arc<Mutex<Vec<CapturedReq>>>)
where
    F: Fn(usize, &CapturedReq) -> (u16, Value) + Send + Sync + 'static,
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
                        let bytes = body.collect().await.unwrap().to_bytes();
                        let cap = CapturedReq {
                            path: parts.uri.path().to_string(),
                            headers: parts
                                .headers
                                .iter()
                                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
                                .collect(),
                            body: String::from_utf8_lossy(&bytes).to_string(),
                        };
                        let idx = {
                            let mut g = log.lock().unwrap();
                            g.push(cap.clone());
                            g.len() - 1
                        };
                        let (status, val) = handler(idx, &cap);
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(status)
                                .body(Full::new(Bytes::from(val.to_string())))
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
    (format!("http://{addr}"), captured)
}

fn sample_questions() -> Vec<DecisionQuestion> {
    vec![
        DecisionQuestion::Predicate {
            name: "is_stale".into(),
            instructions: "Does the description still describe the body?".into(),
        },
        DecisionQuestion::Choice {
            name: "kind".into(),
            instructions: "Choose note type.".into(),
            choices: vec![
                DecisionChoice {
                    value: "pattern".into(),
                    description: "Reusable rule".into(),
                },
                DecisionChoice {
                    value: "decision".into(),
                    description: "Chosen option".into(),
                },
            ],
        },
        DecisionQuestion::Score {
            name: "clarity".into(),
            instructions: "Rate clarity.".into(),
            levels: vec![
                ScoreLevel {
                    label: "low".into(),
                    description: "Unclear".into(),
                },
                ScoreLevel {
                    label: "high".into(),
                    description: "Clear".into(),
                },
            ],
        },
    ]
}

fn assert_rfc4648_vector(raw: &[u8], expected: &str) {
    assert_eq!(base64::encode(raw), expected);
}

#[test]
fn base64_matches_rfc_4648_vectors() {
    for (raw, expected) in [
        (&b""[..], ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foob", "Zm9vYg=="),
        (b"fooba", "Zm9vYmE="),
        (b"foobar", "Zm9vYmFy"),
    ] {
        assert_rfc4648_vector(raw, expected);
    }
}

fn build_png_decision_request() -> DecisionRequest {
    DecisionRequest {
        model: "subq-snap-1.3".into(),
        input: "Note text".into(),
        questions: sample_questions(),
        media: vec![MediaBlock {
            kind: MediaKind::Image,
            source: MediaSource::InlineBytes {
                mime_type: "image/png".into(),
                data: b"PNG".to_vec(),
            },
            resolution: None,
        }],
        payload: PayloadClass::CloudEligible,
    }
}

#[test]
fn systemone_encodes_images_correctly() {
    let req = build_png_decision_request();
    let body = systemone_body(&req).expect("valid body");
    assert_eq!(
        (
            body["model"].as_str(),
            body["questions"]["is_stale"]["type"].as_str(),
            body["questions"]["kind"]["type"].as_str(),
            body["questions"]["clarity"]["type"].as_str(),
        ),
        (
            Some("subq-snap-1.3"),
            Some("noul"),
            Some("choice"),
            Some("score"),
        )
    );
    assert_eq!(
        body["images"][0],
        json!({"mediaType": "image/png", "base64": "UE5H"})
    );
}

#[test]
fn systemone_parses_calibrated_answers() {
    let req = build_png_decision_request();
    let reply = json!({
        "answers": {
            "is_stale": {"noul": 0.91, "confidence": 0.91},
            "kind": {"choice": "pattern", "probabilities": {"pattern": 0.85, "decision": 0.15}, "confidence": 0.85},
            "clarity": {"score": 0.88, "probabilities": {"0": 0.12, "1": 0.88}, "confidence": 0.88}
        },
        "usage": {"input_tokens": 120, "output_tokens": 0, "total_tokens": 120}
    });
    let outcome = parse_systemone_response(&req, &reply).expect("parses");
    assert_eq!(
        (
            outcome.predicates[0].confidence,
            outcome.choices[0].choice.as_str(),
            outcome.usage.total_tokens
        ),
        (Some(0.91), "pattern", 120)
    );
    assert!((outcome.scores[0].score - 0.88).abs() < 1e-12);
}

#[test]
fn systemone_rejects_documents_https_images_and_over_cap_requests() {
    let req = DecisionRequest {
        model: "subq-snap-1.3".into(),
        input: "Note text".into(),
        questions: sample_questions(),
        media: vec![MediaBlock {
            kind: MediaKind::Document,
            source: MediaSource::InlineBytes {
                mime_type: "application/pdf".into(),
                data: b"%PDF".to_vec(),
            },
            resolution: None,
        }],
        payload: PayloadClass::CloudEligible,
    };
    assert!(matches!(
        systemone_body(&req),
        Err(LlmError::PolicyViolation(_))
    ));

    let https_img = DecisionRequest {
        media: vec![MediaBlock {
            kind: MediaKind::Image,
            source: MediaSource::HttpsUri {
                uri: "https://example.com/a.png".into(),
                mime_type: None,
            },
            resolution: None,
        }],
        ..req.clone()
    };
    assert!(matches!(
        systemone_body(&https_img),
        Err(LlmError::PolicyViolation(_))
    ));

    let too_many_imgs = DecisionRequest {
        media: vec![https_img.media[0].clone(); MAX_SYSTEMONE_IMAGES + 1],
        ..req.clone()
    };
    assert!(matches!(
        systemone_body(&too_many_imgs),
        Err(LlmError::PolicyViolation(_))
    ));

    let too_many_qs = DecisionRequest {
        media: Vec::new(),
        questions: (0..=MAX_SYSTEMONE_QUESTIONS)
            .map(|i| DecisionQuestion::Predicate {
                name: format!("q{i}"),
                instructions: "?".into(),
            })
            .collect(),
        ..req
    };
    assert!(matches!(
        systemone_body(&too_many_qs),
        Err(LlmError::PolicyViolation(_))
    ));
}

fn sample_gemini_multimodal_req() -> DecisionRequest {
    DecisionRequest {
        model: "gemini-decision-1".into(),
        input: "Evaluate diagram and PDF".into(),
        questions: sample_questions(),
        media: vec![
            MediaBlock {
                kind: MediaKind::Image,
                source: MediaSource::InlineBytes {
                    mime_type: "image/png".into(),
                    data: b"IMG".to_vec(),
                },
                resolution: Some(MediaResolution::Medium),
            },
            MediaBlock {
                kind: MediaKind::Document,
                source: MediaSource::InlineBytes {
                    mime_type: "application/pdf".into(),
                    data: b"%PDF-1.7".to_vec(),
                },
                resolution: None,
            },
        ],
        payload: PayloadClass::CloudEligible,
    }
}

#[test]
fn gemini_decisions_encodes_multimodal_blocks() {
    let req = sample_gemini_multimodal_req();
    let body = gemini_decision_body(&req).expect("gemini body");
    assert_eq!(
        (
            body["input"][0]["type"].as_str(),
            body["input"][1]["type"].as_str(),
            body["input"][1]["resolution"].as_str(),
            body["input"][2]["type"].as_str(),
            body["input"][2]["mime_type"].as_str(),
        ),
        (
            Some("text"),
            Some("image"),
            Some("medium"),
            Some("document"),
            Some("application/pdf"),
        )
    );
}

#[test]
fn gemini_decisions_parses_modality_usage_and_rejects_bad_uris() {
    let req = sample_gemini_multimodal_req();
    let reply = json!({
        "answers": {
            "is_stale": {"type": "noul", "noul": 0.94, "confidence": 0.94},
            "kind": {"type": "choice", "choice": "decision", "probabilities": {"decision": 0.9, "pattern": 0.1}, "confidence": 0.9},
            "clarity": {"type": "score", "score": 0.95, "probabilities": {"0": 0.05, "1": 0.95}, "confidence": 0.95}
        },
        "usage": {
            "total_input_tokens": 500,
            "input_tokens_by_modality": [{"modality": "text", "tokens": 50}, {"modality": "image", "tokens": 450}],
            "total_output_tokens": 0,
            "total_tokens": 500
        }
    });
    let outcome = parse_gemini_decision_response(&req, &reply).expect("parses");
    assert_eq!(outcome.usage.input_tokens, 500);
    assert_eq!(
        outcome.modality_usage,
        vec![("text".to_owned(), 50), ("image".to_owned(), 450)]
    );

    for bad_uri in ["gs://bucket/file.pdf", "https://youtube.com/watch?v=123"] {
        let bad = DecisionRequest {
            media: vec![MediaBlock {
                kind: MediaKind::Document,
                source: MediaSource::HttpsUri {
                    uri: bad_uri.into(),
                    mime_type: None,
                },
                resolution: None,
            }],
            ..req.clone()
        };
        assert!(matches!(bad.validate(), Err(LlmError::PolicyViolation(_))));
    }
}

fn fast_retry_http_client() -> HttpClient {
    HttpClient::with_policy(RetryPolicy {
        max_retries: 2,
        base_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(20),
        request_timeout: Duration::from_secs(5),
        max_response_bytes: 1024 * 1024,
    })
    .unwrap()
}

fn single_stale_request(model: &str, payload: PayloadClass) -> DecisionRequest {
    DecisionRequest {
        model: model.into(),
        input: "Body".into(),
        questions: vec![DecisionQuestion::Predicate {
            name: "is_stale".into(),
            instructions: "?".into(),
        }],
        media: Vec::new(),
        payload,
    }
}

#[tokio::test]
async fn systemone_retries_529_and_gemini_uses_x_goog_api_key_over_http() {
    let (base, captured) = spawn_judge_mock(|idx, cap| {
        if cap.path == "/v1/systemone" {
            if idx == 0 {
                return (529, json!({"error": "overloaded"}));
            }
            return (
                200,
                json!({
                    "answers": {"is_stale": {"noul": 0.8, "confidence": 0.8}},
                    "usage": {"input_tokens": 10, "output_tokens": 0, "total_tokens": 10}
                }),
            );
        }
        (
            200,
            json!({
                "answers": {"is_stale": {"type": "noul", "noul": 0.85, "confidence": 0.85}},
                "usage": {"total_input_tokens": 15, "total_output_tokens": 0, "total_tokens": 15}
            }),
        )
    })
    .await;

    let http = fast_retry_http_client();
    let sys_backend = SystemOneBackend::new(
        SystemOneClient::new(http.clone()),
        LoopbackEndpoint::parse(&base).unwrap(),
        None,
    );
    let res = sys_backend
        .decide(&single_stale_request(
            "subq-snap-1.3",
            PayloadClass::LocalOnly,
        ))
        .await
        .expect("529 retried ok");
    assert!((res.predicates[0].probability - 0.8).abs() < 1e-12);

    let gem_backend = GeminiDecisionsBackend::new(
        GeminiDecisionsClient::new(http),
        CloudEndpoint::from_test_http(&base).unwrap(),
        Some(RedactedSecret::new("AQ.TestSecretKey").unwrap()),
    );
    let g_res = gem_backend
        .decide(&single_stale_request(
            "gemini-decision-1",
            PayloadClass::CloudEligible,
        ))
        .await
        .expect("gemini ok");
    assert_eq!(g_res.predicates[0].confidence, Some(0.85));

    let calls = captured.lock().unwrap();
    assert_eq!(
        (calls.len(), calls[2].path.as_str()),
        (3, "/v1beta/decisions")
    );
    assert!(
        calls[2]
            .headers
            .iter()
            .any(|(k, v)| k == "x-goog-api-key" && v == "AQ.TestSecretKey")
    );
}

fn mock_noul_ok(noul: f64, confidence: f64) -> (u16, serde_json::Value) {
    (
        200,
        json!({
            "answers": {"is_stale": {"type": "noul", "noul": noul, "confidence": confidence}},
            "usage": {"total_input_tokens": 12, "total_output_tokens": 0, "total_tokens": 12}
        }),
    )
}

#[tokio::test]
async fn w49c_gemini_decision_v2_falls_back_to_v1_on_404_and_429() {
    use crate::{GEMINI_DECISION_V1_MODEL, GEMINI_DECISION_V2_MODEL};
    let (base, captured) = spawn_judge_mock(|idx, _cap| match idx {
        0 => (404, json!({"error": "model gemini-decision-2 not found"})),
        1 => mock_noul_ok(0.72, 0.88),
        2 => (429, json!({"error": "rate limited"})),
        _ => mock_noul_ok(0.91, 0.94),
    })
    .await;
    let client = GeminiDecisionsClient::new(fast_retry_http_client());
    let ep = CloudEndpoint::from_test_http(&base).unwrap();
    let secret = RedactedSecret::new("AQ.TestSecretKey").unwrap();
    let req = single_stale_request(GEMINI_DECISION_V2_MODEL, PayloadClass::CloudEligible);

    let res404 = client.decisions(&ep, Some(&secret), &req).await.unwrap();
    assert!((res404.predicates[0].probability - 0.72).abs() < 1e-12);
    let res429 = client.decisions(&ep, Some(&secret), &req).await.unwrap();
    assert!((res429.predicates[0].probability - 0.91).abs() < 1e-12);

    let calls = captured.lock().unwrap();
    let models: Vec<String> = calls
        .iter()
        .map(|c| {
            serde_json::from_str::<serde_json::Value>(&c.body).unwrap()["model"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        models,
        vec![
            GEMINI_DECISION_V2_MODEL,
            GEMINI_DECISION_V1_MODEL,
            GEMINI_DECISION_V2_MODEL,
            GEMINI_DECISION_V1_MODEL,
        ]
    );
}

#[tokio::test]
async fn w49c_gemini_decision_v2_skips_fallback_when_headroom_exhausted() {
    use crate::{
        DecisionTarget, GEMINI_DECISION_V1_MODEL, GEMINI_DECISION_V2_MODEL,
        GeminiDecisionFallbackConfig, MIN_FALLBACK_DEADLINE_HEADROOM_MS,
    };
    let (base, captured) =
        spawn_judge_mock(|_idx, _cap| (404, json!({"error": "no headroom"}))).await;
    let client = GeminiDecisionsClient::new(fast_retry_http_client());
    let ep = CloudEndpoint::from_test_http(&base).unwrap();
    let secret = RedactedSecret::new("AQ.TestSecretKey").unwrap();
    let req = single_stale_request(GEMINI_DECISION_V2_MODEL, PayloadClass::CloudEligible);
    let tight = GeminiDecisionFallbackConfig {
        fallback_model: Some(GEMINI_DECISION_V1_MODEL.to_owned()),
        min_headroom: Duration::from_millis(MIN_FALLBACK_DEADLINE_HEADROOM_MS),
        total_deadline: Duration::from_millis(100),
    };
    let target = DecisionTarget {
        endpoint: &ep,
        secret: Some(&secret),
    };
    let err = client
        .decisions_with_fallback(target, &req, &tight)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        LlmError::NonRetryableHttp { status: 404, .. }
    ));
    assert_eq!(
        captured.lock().unwrap().len(),
        1,
        "tight deadline must not issue a fallback request"
    );
}
