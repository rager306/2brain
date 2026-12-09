//! Unit and in-process mock HTTP tests for `tb-web` SSRF, redirect, header, cap, and fixture gates.

use std::net::IpAddr;

use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tb_app::{
    FetchPortRequest, ResearchFetchPort, ResearchPortError, ResearchSearchPort, SearchPortRequest,
};
use tb_research::{QueryScreener, ScreenedQuery};
use tokio::net::TcpListener;

use crate::*;

struct PassScreener;
impl QueryScreener for PassScreener {
    fn screen_query(&self, raw: &str) -> Result<String, String> {
        Ok(raw.to_owned())
    }
}

#[test]
fn ssrf_blocks_all_private_loopback_imds_mapped_ipv6_and_non_443_urls() {
    let blocked_urls = [
        "http://example.com/a",
        "https://user:pass@example.com/a",
        "https://localhost/a",
        "https://localhost./a",
        "https://sub.localhost/a",
        "https://127.0.0.1/a",
        "https://10.0.0.1/a",
        "https://100.64.0.1/a",
        "https://169.254.169.254/latest/meta-data/",
        "https://172.16.0.5/a",
        "https://192.168.1.1/a",
        "https://[::1]/a",
        "https://[fc00::1]/a",
        "https://[fe80::1]/a",
        "https://[::ffff:127.0.0.1]/a",
        "https://[::ffff:169.254.169.254]/a",
        "https://[2001:db8::1]/a",
        "https://[2002:7f00:0001::1]/a",
        "https://[fe80::1%25eth0]/a",
        "https://example.com:8443/internal",
        "https://example.com:6443/k8s",
    ];
    for url in blocked_urls {
        let res = validate_fetch_url(url);
        assert!(
            matches!(res, Err(ResearchPortError::SsrfBlocked(_))),
            "expected SsrfBlocked for '{url}', got {res:?}"
        );
    }

    assert!(validate_fetch_url("https://docs.rs/hyper/latest/hyper/?q=1#frag").is_ok());
    assert!(is_globally_routable_ip(
        "93.184.216.34".parse::<IpAddr>().unwrap()
    ));
    assert!(is_globally_routable_ip(
        "2606:2800:220:1:248:1893:25c8:1946"
            .parse::<IpAddr>()
            .unwrap()
    ));
    assert!(!is_globally_routable_ip(
        "::127.0.0.1".parse::<IpAddr>().unwrap()
    ));
    assert!(!is_globally_routable_ip(
        "64:ff9b::1".parse::<IpAddr>().unwrap()
    ));
    assert!(!is_globally_routable_ip(
        "3fff::1".parse::<IpAddr>().unwrap()
    ));

    assert!(matches!(
        validate_search_endpoint("https://search.example.org/search?foo=1"),
        Err(ResearchPortError::PolicyViolation(_))
    ));
    assert_eq!(percent_encode_rfc3986("a&b=c#d e"), "a%26b%3Dc%23d%20e");
}

#[test]
fn search_parsers_handle_searxng_and_brave_and_reject_malformed() {
    let searx: serde_json::Value = serde_json::json!({
        "results": [
            {"url": "https://docs.rs/a", "title": "A", "content": "alpha"}
        ]
    });
    let hits = parse_search_hits(&searx, SearchWireFormat::SearxngJson, 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].url, "https://docs.rs/a");

    let brave: serde_json::Value = serde_json::json!({
        "web": {
            "results": [
                {"url": "https://rust-lang.org/", "title": "Rust", "description": "fast"}
            ]
        }
    });
    let bhits = parse_search_hits(&brave, SearchWireFormat::BraveJson, 5).unwrap();
    assert_eq!(bhits.len(), 1);
    assert_eq!(bhits[0].snippet, "fast");

    assert!(matches!(
        parse_search_hits(&serde_json::json!({}), SearchWireFormat::BraveJson, 5),
        Err(ResearchPortError::Parse(_))
    ));
}

async fn spawn_mock_http_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..5 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(mock_http_handler);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    (addr, server)
}

async fn mock_http_handler(
    req: http::Request<hyper::body::Incoming>,
) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let ae = req
        .headers()
        .get("accept-encoding")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(ae, "identity", "must send Accept-Encoding: identity");
    let resp = match req.uri().path() {
        "/redirect" => Response::builder()
            .status(StatusCode::FOUND)
            .header("location", "https://127.0.0.1/secret")
            .body(Full::new(Bytes::new()))
            .unwrap(),
        "/gzip" => Response::builder()
            .status(StatusCode::OK)
            .header("content-encoding", "gzip")
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from_static(b"fake")))
            .unwrap(),
        "/big" => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from(vec![b'a'; 2048])))
            .unwrap(),
        "/search-err" => Response::builder()
            .status(StatusCode::FORBIDDEN)
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from_static(b"bad key super-secret-xyz")))
            .unwrap(),
        _ => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain")
            .body(Full::new(Bytes::from_static(b"hello world")))
            .unwrap(),
    };
    Ok(resp)
}

#[tokio::test]
async fn mock_http_enforces_no_redirects_identity_cap_and_secret_scrubbing() {
    let (addr, server) = spawn_mock_http_server().await;
    let fetcher = HttpsFetchClient::new_test_loopback().unwrap();

    let redir = fetcher
        .fetch(&FetchPortRequest {
            url: format!("http://{addr}/redirect"),
            max_bytes: 1024,
            timeout_ms: 2000,
        })
        .await;
    assert!(matches!(redir, Err(ResearchPortError::PolicyViolation(_))));

    let gz = fetcher
        .fetch(&FetchPortRequest {
            url: format!("http://{addr}/gzip"),
            max_bytes: 1024,
            timeout_ms: 2000,
        })
        .await;
    assert!(matches!(gz, Err(ResearchPortError::PolicyViolation(_))));

    let big = fetcher
        .fetch(&FetchPortRequest {
            url: format!("http://{addr}/big"),
            max_bytes: 256,
            timeout_ms: 2000,
        })
        .await;
    assert!(matches!(big, Err(ResearchPortError::PolicyViolation(_))));

    let key = RedactedSecret::new("super-secret-xyz").unwrap();
    let searcher = HttpsSearchClient::new_test_loopback(
        &format!("http://{addr}/search-err"),
        SearchWireFormat::BraveJson,
        Some(key),
    )
    .unwrap();
    let q = ScreenedQuery::screen("rust graph", &PassScreener).unwrap();
    let err = searcher
        .search(&SearchPortRequest {
            query: q,
            limit: 5,
            timeout_ms: 2000,
        })
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("super-secret-xyz"), "secret leaked: {msg}");
    assert!(msg.contains("<redacted>"));

    let ok = fetcher
        .fetch(&FetchPortRequest {
            url: format!("http://{addr}/ok"),
            max_bytes: 1024,
            timeout_ms: 2000,
        })
        .await
        .unwrap();
    assert_eq!(ok.body, "hello world");
    server.abort();
}

#[tokio::test]
async fn fixture_port_supports_deterministic_search_fetch_and_straggler_timeout() {
    let raw = serde_json::json!({
        "default_hits": [
            {"url": "https://docs.example.org/fast", "title": "Fast", "snippet": "fast"}
        ],
        "pages": {
            "https://docs.example.org/fast": {
                "body": "compressed sparse row content",
                "simulated_latency_ms": 50
            },
            "https://docs.example.org/slow": {
                "body": "late text",
                "simulated_latency_ms": 5000
            }
        }
    })
    .to_string();
    let port = FixtureResearchPort::from_json_str(&raw).unwrap();
    let q = ScreenedQuery::screen("csr", &PassScreener).unwrap();
    let s = port
        .search(&SearchPortRequest {
            query: q,
            limit: 5,
            timeout_ms: 1000,
        })
        .await
        .unwrap();
    assert_eq!(s.hits.len(), 1);

    let fast = port
        .fetch(&FetchPortRequest {
            url: "https://docs.example.org/fast".to_owned(),
            max_bytes: 1024,
            timeout_ms: 500,
        })
        .await
        .unwrap();
    assert_eq!(fast.body, "compressed sparse row content");

    let slow = port
        .fetch(&FetchPortRequest {
            url: "https://docs.example.org/slow".to_owned(),
            max_bytes: 1024,
            timeout_ms: 500,
        })
        .await;
    assert!(matches!(slow, Err(ResearchPortError::Timeout(_))));
}
