//! The proxy end to end: a fake Stilebase and a fake site, the gate between them, requests from a visitor.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use stilebase_gate::config::Config;
use stilebase_gate::proxy;

const KEY: &str = "sbk_8f14e45fceea467a95751e2a5e4c8a01_3eeb078b24345866e15397844ac08818b439ba8b9e71f66e18addd3555721c7b";
const GATEWAY: &str = "8f14e45f-ceea-467a-9575-1e2a5e4c8a01";
const PAYMENT: &str = "eyJ4NDAyVmVyc2lvbiI6Mn0=";
const GPTBOT: &str = "Mozilla/5.0; compatible; GPTBot/1.2";

#[derive(Clone, Debug)]
struct Call {
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

impl Call {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// What a fake server answers: status, headers, body.
type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);
type Handler = Arc<dyn Fn(&Call) -> Answer + Send + Sync>;

#[derive(Clone)]
struct Fake {
    addr: SocketAddr,
    calls: Arc<Mutex<Vec<Call>>>,
    handler: Arc<Mutex<Handler>>,
}

impl Fake {
    async fn start(handler: impl Fn(&Call) -> Answer + Send + Sync + 'static) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Fake {
            addr: listener.local_addr().unwrap(),
            calls: Arc::default(),
            handler: Arc::new(Mutex::new(Arc::new(handler))),
        };
        let serving = fake.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let fake = serving.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let fake = fake.clone();
                        async move {
                            let path = request.uri().path_and_query().unwrap().as_str().to_string();
                            let headers = request.headers().clone();
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            let call = Call {
                                path,
                                headers,
                                body,
                            };
                            fake.calls.lock().unwrap().push(call.clone());
                            let handler = fake.handler.lock().unwrap().clone();
                            // off the runtime: a slow fake never holds up the gate's own tasks
                            let (status, headers, body) =
                                tokio::task::spawn_blocking(move || handler(&call))
                                    .await
                                    .unwrap();
                            let mut response = Response::builder().status(status);
                            for (name, value) in headers {
                                response = response.header(name, value);
                            }
                            Ok::<_, Infallible>(
                                response.body(Full::new(Bytes::from(body))).unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        fake
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn calls(&self, path: &str) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.path.contains(path))
            .cloned()
            .collect()
    }

    fn answer(&self, handler: impl Fn(&Call) -> Answer + Send + Sync + 'static) {
        *self.handler.lock().unwrap() = Arc::new(handler);
    }
}

fn settings() -> Value {
    serde_json::from_str(include_str!("../spec/conformance/settings.example.json")).unwrap()
}

fn json_answer(value: Value) -> Answer {
    (
        200,
        vec![("content-type", "application/json".into())],
        value.to_string().into_bytes(),
    )
}

/// Stilebase: the example settings, and `decide` / `settle` as given.
async fn stilebase(decide: Value, settle: Value) -> Fake {
    Fake::start(move |call| {
        if call.path.ends_with("/settings") {
            json_answer(settings())
        } else if call.path.ends_with("/decide") {
            json_answer(decide.clone())
        } else {
            json_answer(settle.clone())
        }
    })
    .await
}

/// The site: its page, a big page, and a 502.
async fn site() -> Fake {
    Fake::start(|call| match call.path.as_str() {
        "/big" => (200, vec![], vec![b'x'; 5000]),
        "/broken" => (502, vec![("x-site", "yes".into())], b"bad gateway".to_vec()),
        _ => (
            200,
            vec![
                ("cache-control", "public, max-age=600".into()),
                ("x-site", "yes".into()),
            ],
            b"the page".to_vec(),
        ),
    })
    .await
}

async fn closed_port() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}")
}

/// The gate in front of `upstream`, asking `api`; its address.
async fn gate(key: &str, api: &str, upstream: &str) -> SocketAddr {
    gate_with(key, api, upstream, &[], std::future::pending()).await
}

/// The gate with more settings, stopping when `shutdown` resolves.
async fn gate_with(
    key: &str,
    api: &str,
    upstream: &str,
    more: &[(&'static str, &str)],
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> SocketAddr {
    gate_and_health(key, api, upstream, more, shutdown).await.0
}

/// The gate and its health port.
async fn gate_and_health(
    key: &str,
    api: &str,
    upstream: &str,
    more: &[(&'static str, &str)],
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> (SocketAddr, SocketAddr) {
    let mut env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY", key.to_string()),
        ("STILEBASE_API_URL", api.to_string()),
        ("STILEBASE_UPSTREAM", upstream.to_string()),
        ("STILEBASE_UPSTREAM_TIMEOUT_MS", "2000".to_string()),
        ("STILEBASE_DRAIN_IDLE_S", "0".to_string()),
    ]);
    for (name, value) in more {
        env.insert(name, value.to_string());
    }
    let config = Config::from(|name| env.get(name).cloned()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let health = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let health_addr = health.local_addr().unwrap();
    tokio::spawn(proxy::run(listener, Some(health), config, shutdown));
    (addr, health_addr)
}

struct Got {
    status: u16,
    headers: HeaderMap,
    body: Bytes,
}

async fn get(gate: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Got {
    let client: Client<HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build(HttpConnector::new());
    let mut request = Request::builder().uri(format!("http://{gate}{path}"));
    // shop.example.com unless the request names its own host
    if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
        request = request.header("host", "shop.example.com");
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = client
        .request(request.body(Full::new(Bytes::new())).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Got {
        status,
        headers,
        body,
    }
}

fn header<'a>(got: &'a Got, name: &str) -> Option<&'a str> {
    got.headers.get(name).map(|v| v.to_str().unwrap())
}

#[tokio::test]
async fn without_a_key_everyone_passes_and_payments_never_reach_the_site() {
    let site = site().await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    let got = get(
        gate,
        "/listings/2?x=1",
        &[
            ("payment-signature", PAYMENT),
            ("x-forwarded-for", "198.51.100.9"),
        ],
    )
    .await;
    assert_eq!((got.status, &got.body[..]), (200, &b"the page"[..]));
    let sent = &site.calls("/listings/2?x=1")[0];
    assert!(sent.headers.get("payment-signature").is_none());
    assert_eq!(sent.headers["x-forwarded-for"], "198.51.100.9, 127.0.0.1");
    assert_eq!(
        sent.headers["x-forwarded-proto"], "https",
        "the scheme Stilebase is told"
    );
    get(gate, "/proto", &[("x-forwarded-proto", "ftp")]).await;
    assert_eq!(
        site.calls("/proto")[0].headers["x-forwarded-proto"],
        "https",
        "a visitor's own never reaches the site"
    );
    assert_eq!(sent.headers["host"], "shop.example.com");
}

#[tokio::test]
async fn stilebase_answers_the_402_and_the_site_is_never_asked() {
    let site = site().await;
    let api = stilebase(json!({"action": "respond", "status": 402, "headers": {"payment-required": "x"}, "body": "{}"}), json!({}))
        .await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    let got = get(
        gate,
        "/listings/2",
        &[("user-agent", GPTBOT), ("cookie", "s=1; stilebase_pass=p")],
    )
    .await;
    assert_eq!(got.status, 402);
    assert_eq!(header(&got, "cache-control"), Some("no-store"));
    assert_eq!(header(&got, "payment-required"), Some("x"));
    assert!(site.calls("/listings").is_empty());

    let settings = &api.calls("/settings")[0];
    assert_eq!(settings.path, format!("/v1/gate/sites/{GATEWAY}/settings"));
    assert!(settings.headers["stilebase-client"]
        .to_str()
        .unwrap()
        .starts_with("stilebase-gate/"));
    let decide = &api.calls("/decide")[0];
    assert!(decide.headers["stilebase-signature"]
        .to_str()
        .unwrap()
        .starts_with("v2="));
    let body = decide.json();
    assert_eq!(
        body["request"],
        json!({"method": "GET", "scheme": "https", "path": "/listings/2"})
    );
    assert_eq!(body["client_ip"], "127.0.0.1");
    assert_eq!(body["cookies"], json!({"stilebase_pass": "p"}));
    assert_eq!(body["credentials"], true);
}

#[tokio::test]
async fn a_paid_answer_is_held_settled_and_never_cached() {
    let site = site().await;
    let decide = json!({"action": "pass", "settle_after": {"max_bytes": 1000}, "response_headers": {"x-a": "1"}});
    let api = stilebase(
        decide,
        json!({"action": "pass", "response_headers": {"payment-response": "receipt"}}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    let got = get(
        gate,
        "/listings/2",
        &[("user-agent", GPTBOT), ("payment-signature", PAYMENT)],
    )
    .await;
    assert_eq!((got.status, &got.body[..]), (200, &b"the page"[..]));
    assert_eq!(header(&got, "payment-response"), Some("receipt"));
    assert_eq!(header(&got, "x-a"), Some("1"));
    assert_eq!(header(&got, "cache-control"), Some("private, no-store"));
    assert_eq!(header(&got, "content-length"), Some("8"));
    assert!(site.calls("/listings/2")[0]
        .headers
        .get("payment-signature")
        .is_none());

    let settle = api.calls("/settle")[0].json();
    let sha = hex::encode(Sha256::digest(b"the page"));
    assert_eq!(
        settle["delivery"],
        json!({"status": 200, "size": 8, "sha256": sha})
    );
    assert_eq!(
        settle["headers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| h[0] == "payment-signature")
            .count(),
        1
    );
}

#[tokio::test]
async fn a_paid_answer_too_large_to_hold_is_503_and_never_settled() {
    let site = site().await;
    let api = stilebase(
        json!({"action": "pass", "settle_after": {"max_bytes": 1000}}),
        json!({"action": "pass"}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    let got = get(gate, "/big", &[("payment-signature", PAYMENT)]).await;
    assert_eq!(got.status, 503);
    assert_eq!(&got.body[..], br#"{"error":"answer_not_payable"}"#);
    assert!(got.headers.get("retry-after").is_none());
    assert!(api.calls("/settle").is_empty());
}

#[tokio::test]
async fn a_settle_without_an_answer_is_503_never_the_page() {
    let site = site().await;
    let api = stilebase(
        json!({"action": "pass", "settle_after": {"max_bytes": 1000}}),
        json!({}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    api.answer(|call| {
        if call.path.ends_with("/settle") {
            (500, vec![], vec![])
        } else if call.path.ends_with("/settings") {
            json_answer(settings())
        } else {
            json_answer(json!({"action": "pass", "settle_after": {"max_bytes": 1000}}))
        }
    });
    let got = get(gate, "/listings/2", &[("payment-signature", PAYMENT)]).await;
    assert_eq!((got.status, header(&got, "retry-after")), (503, Some("5")));
    assert_eq!(&got.body[..], br#"{"error":"payment_outcome_unknown"}"#);
}

#[tokio::test]
async fn when_stilebase_fails_people_pass_and_a_payment_gets_503() {
    let site = site().await;
    let api = stilebase(json!({}), json!({})).await;
    api.answer(|call| {
        if call.path.ends_with("/settings") {
            json_answer(settings())
        } else {
            (500, vec![], vec![])
        }
    });
    let gate = gate(KEY, &api.url(), &site.url()).await;
    assert_eq!(get(gate, "/listings/2", &[]).await.status, 200);
    let paid = get(gate, "/listings/3", &[("payment-signature", PAYMENT)]).await;
    assert_eq!(
        (paid.status, header(&paid, "retry-after")),
        (503, Some("5"))
    );
    assert!(site.calls("/listings/3").is_empty());
}

#[tokio::test]
async fn a_site_that_cant_be_reached_is_502_to_go_around_and_503_for_a_payment() {
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate(KEY, &api.url(), &closed_port().await).await;
    let got = get(gate, "/listings/2", &[]).await;
    assert_eq!(
        (got.status, header(&got, "stilebase-gate")),
        (502, Some("unreachable"))
    );
    let paid = get(gate, "/listings/2", &[("payment-signature", PAYMENT)]).await;
    assert_eq!(
        (paid.status, header(&paid, "retry-after")),
        (503, Some("5"))
    );
}

#[tokio::test]
async fn the_sites_own_502_goes_out_as_503() {
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    let got = get(gate, "/broken", &[]).await;
    assert_eq!(got.status, 503);
    assert_eq!(header(&got, "x-stilebase-upstream-status"), Some("502"));
    assert_eq!(&got.body[..], b"bad gateway");
}

#[tokio::test]
async fn remembered_passes_and_skipped_paths_ask_nothing() {
    let site = site().await;
    let api = stilebase(
        json!({"action": "pass", "remember": {"seconds": 60}}),
        json!({}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    for _ in 0..3 {
        assert_eq!(
            get(
                gate,
                "/listings/2",
                &[("user-agent", "Mozilla/5.0 Chrome/131")]
            )
            .await
            .status,
            200
        );
    }
    assert_eq!(api.calls("/decide").len(), 1);
    assert_eq!(get(gate, "/static/site.css", &[]).await.status, 200);
    assert_eq!(api.calls("/decide").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_site_that_took_the_request_is_503_never_sent_around() {
    let site = Fake::start(|_| {
        std::thread::sleep(Duration::from_millis(2500));
        (200, vec![], b"late".to_vec())
    })
    .await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    let got = get(gate, "/slow", &[]).await;
    assert_eq!(
        (got.status, &got.body[..]),
        (503, &br#"{"error":"gate_failed"}"#[..])
    );
}

#[tokio::test]
async fn stilebases_own_502_goes_out_as_503() {
    let site = site().await;
    let api = stilebase(
        json!({"action": "respond", "status": 502, "body": "no"}),
        json!({}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    let got = get(gate, "/listings/2", &[]).await;
    assert_eq!(got.status, 503);
    assert_eq!(header(&got, "x-stilebase-upstream-status"), Some("502"));
    assert!(site.calls("/listings").is_empty());
}

#[tokio::test]
async fn a_pass_with_headers_to_add_is_never_remembered() {
    let site = site().await;
    let decide = json!({"action": "pass", "remember": {"seconds": 60}, "response_headers": {"x-robots-tag": "noai"}});
    let api = stilebase(decide, json!({})).await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    for _ in 0..2 {
        let got = get(gate, "/listings/2", &[]).await;
        assert_eq!(header(&got, "x-robots-tag"), Some("noai"));
    }
    assert_eq!(api.calls("/decide").len(), 2);
}

#[tokio::test]
async fn the_ip_header_is_read_only_from_a_trusted_proxy() {
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let trusting = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[("STILEBASE_TRUSTED_PROXIES", "127.0.0.1")],
        std::future::pending(),
    )
    .await;
    get(
        trusting,
        "/a",
        &[("x-forwarded-for", "203.0.113.7, 127.0.0.1")],
    )
    .await;
    assert_eq!(api.calls("/decide")[0].json()["client_ip"], "203.0.113.7");
    let other = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[("STILEBASE_TRUSTED_PROXIES", "10.0.0.0/8")],
        std::future::pending(),
    )
    .await;
    get(other, "/b", &[("x-forwarded-for", "203.0.113.7")]).await;
    assert_eq!(
        api.calls("/decide")[1].json()["client_ip"],
        "127.0.0.1",
        "a visitor's header from any other peer is ignored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paid_request_past_its_time_limit_is_503() {
    let site = site().await;
    let api = Fake::start(|call| {
        if call.path.ends_with("/settings") {
            json_answer(settings())
        } else if call.path.ends_with("/decide") {
            std::thread::sleep(Duration::from_millis(1500));
            json_answer(json!({"action": "pass", "settle_after": {"max_bytes": 1000}}))
        } else {
            json_answer(json!({"action": "pass"}))
        }
    })
    .await;
    let gate = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[("STILEBASE_PAID_BUDGET_MS", "800")],
        std::future::pending(),
    )
    .await;
    let got = get(gate, "/listings/2", &[("payment-signature", PAYMENT)]).await;
    assert_eq!((got.status, header(&got, "retry-after")), (503, Some("5")));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(site.calls("/listings").is_empty(), "its handling stopped");
    assert!(
        api.calls("/settle").is_empty(),
        "never settled after the 503"
    );
}

#[tokio::test]
async fn the_hold_budget_counts_the_bytes_held() {
    let site = site().await;
    let api = stilebase(
        json!({"action": "pass", "settle_after": {"max_bytes": 5000}}),
        json!({"action": "pass"}),
    )
    .await;
    let roomy = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[("STILEBASE_HOLD_BUDGET_BYTES", "2048")],
        std::future::pending(),
    )
    .await;
    let got = get(roomy, "/listings/2", &[("payment-signature", PAYMENT)]).await;
    assert_eq!(
        got.status, 200,
        "a small page fits though max_bytes doesn't"
    );
    let tight = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[("STILEBASE_HOLD_BUDGET_BYTES", "4")],
        std::future::pending(),
    )
    .await;
    let got = get(tight, "/listings/3", &[("payment-signature", PAYMENT)]).await;
    assert_eq!((got.status, header(&got, "retry-after")), (503, Some("5")));
    assert_eq!(
        api.calls("/settle").len(),
        1,
        "only the page that fit was settled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_upload_doesnt_count_against_the_upstream_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[("STILEBASE_UPSTREAM_TIMEOUT_MS", "500")],
        std::future::pending(),
    )
    .await;
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    stream
        .write_all(b"POST /upload HTTP/1.1\r\nhost: shop.example.com\r\ncontent-length: 10\r\nconnection: close\r\n\r\nhello")
        .await
        .unwrap();
    // an upload that keeps moving, longer in all than the timeout
    for piece in [b"w", b"o", b"r", b"l", b"d"] {
        tokio::time::sleep(Duration::from_millis(300)).await;
        stream.write_all(piece).await.unwrap();
    }
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert_eq!(&site.calls("/upload")[0].body[..], b"helloworld");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_shutdown_requests_under_way_finish() {
    let site = Fake::start(|_| {
        std::thread::sleep(Duration::from_millis(600));
        (200, vec![], b"done".to_vec())
    })
    .await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let gate = gate_with("", &closed_port().await, &site.url(), &[], async move {
        let _ = stopped.await;
    })
    .await;
    let asking = tokio::spawn(async move { get(gate, "/slow", &[]).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop.send(()).unwrap();
    let got = asking.await.unwrap();
    assert_eq!((got.status, &got.body[..]), (200, &b"done"[..]));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        tokio::net::TcpStream::connect(gate).await.is_err(),
        "no new connections"
    );
}

#[tokio::test]
async fn a_site_that_never_finishes_connecting_is_unreachable() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap();
    tokio::spawn(async move {
        let mut kept = vec![];
        loop {
            kept.push(silent.accept().await.unwrap()); // takes the connection, never answers the TLS handshake
        }
    });
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate_with(
        KEY,
        &api.url(),
        &format!("https://{addr}"),
        &[("STILEBASE_UPSTREAM_CONNECT_TIMEOUT_MS", "300")],
        std::future::pending(),
    )
    .await;
    let started = std::time::Instant::now();
    let got = get(gate, "/listings/2", &[]).await;
    assert_eq!(
        (got.status, header(&got, "stilebase-gate")),
        (502, Some("unreachable"))
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_that_stalls_times_out_as_503() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[("STILEBASE_UPSTREAM_TIMEOUT_MS", "400")],
        std::future::pending(),
    )
    .await;
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    stream
        .write_all(
            b"POST /upload HTTP/1.1\r\nhost: shop.example.com\r\ncontent-length: 10\r\n\r\nhello",
        )
        .await
        .unwrap();
    let mut answer = vec![0; 1024];
    let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut answer))
        .await
        .unwrap()
        .unwrap();
    let answer = String::from_utf8_lossy(&answer[..read]);
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
}

#[tokio::test]
async fn x_forwarded_proto_is_kept_from_a_trusted_proxy() {
    let site = site().await;
    let gate = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_TRUSTED_PROXIES", "127.0.0.1")],
        std::future::pending(),
    )
    .await;
    get(gate, "/proto", &[("x-forwarded-proto", "https")]).await;
    assert_eq!(
        site.calls("/proto")[0].headers["x-forwarded-proto"],
        "https"
    );
}

/// Sends raw bytes to the gate and reads its answer (the connection closed by `connection: close`).
async fn raw(gate: SocketAddr, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test]
async fn payment_headers_spelled_with_underscores_and_proxy_credentials_never_reach_the_site() {
    let site = site().await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    let answer = raw(
        gate,
        b"GET /u HTTP/1.1\r\nhost: a\r\nX_Payment: p\r\nPayment_Signature: p\r\nProxy-Authorization: Basic x\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let sent = &site.calls("/u")[0].headers;
    assert!(sent.get("x_payment").is_none() && sent.get("payment_signature").is_none());
    assert!(sent.get("proxy-authorization").is_none());
}

#[tokio::test]
async fn an_x_forwarded_for_with_bytes_outside_ascii_still_reaches_the_site() {
    let site = site().await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    let answer = raw(gate, b"GET /x HTTP/1.1\r\nhost: a\r\nX-Forwarded-For: 203.0.113.9, \xff\r\nconnection: close\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert_eq!(
        site.calls("/x")[0].headers["x-forwarded-for"].as_bytes(),
        b"203.0.113.9, \xff, 127.0.0.1"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paid_request_whose_agent_leaves_is_never_settled() {
    use tokio::io::AsyncWriteExt;
    let site = Fake::start(|_| {
        std::thread::sleep(Duration::from_millis(800));
        (200, vec![], b"late page".to_vec())
    })
    .await;
    let api = stilebase(
        json!({"action": "pass", "settle_after": {"max_bytes": 1000}}),
        json!({"action": "pass"}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    stream
        .write_all(
            format!("GET /p HTTP/1.1\r\nhost: a\r\npayment-signature: {PAYMENT}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(stream);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        api.calls("/settle").is_empty(),
        "nobody got the page: nothing settled"
    );
}

#[tokio::test]
async fn a_named_ip_header_from_a_visitor_is_replaced_by_the_connections_address() {
    let site = site().await;
    let gate = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_IP_HEADER", "x-real-ip")],
        std::future::pending(),
    )
    .await;
    get(gate, "/r", &[("x-real-ip", "1.2.3.4")]).await;
    assert_eq!(site.calls("/r")[0].headers["x-real-ip"], "127.0.0.1");
}

const SECRET: &str = "s3cret-s3cret-s3cret-s3cret-s3cret-1";
const NEXT: &str = "n3xt-n3xt-n3xt-n3xt-n3xt-n3xt-n3xt-2";

#[tokio::test]
async fn the_origin_secret_makes_a_cdn_trusted_and_goes_no_further() {
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let both = format!("{SECRET},{NEXT}");
    let more = [
        ("STILEBASE_ORIGIN_SECRETS", both.as_str()),
        ("STILEBASE_IP_HEADER", "CloudFront-Viewer-Address"),
    ];
    let gate = gate_with(KEY, &api.url(), &site.url(), &more, std::future::pending()).await;
    let viewer = ("cloudfront-viewer-address", "203.0.113.7:46532");
    get(
        gate,
        "/a",
        &[
            ("x-stilebase-origin", SECRET),
            viewer,
            ("cloudfront-forwarded-proto", "http"),
        ],
    )
    .await;
    get(gate, "/b", &[("x-stilebase-origin", NEXT), viewer]).await;
    get(
        gate,
        "/c",
        &[
            (
                "x-stilebase-origin",
                "wrong-wrong-wrong-wrong-wrong-wrong-0",
            ),
            viewer,
        ],
    )
    .await;
    get(gate, "/d", &[viewer]).await;
    let decided: Vec<Value> = api.calls("/decide").iter().map(|c| c.json()).collect();
    let ips: Vec<&Value> = decided.iter().map(|d| &d["client_ip"]).collect();
    assert_eq!(
        ips,
        [
            &json!("203.0.113.7"),
            &json!("203.0.113.7"),
            &json!("127.0.0.1"),
            &json!("127.0.0.1")
        ]
    );
    for d in &decided {
        let names: Vec<&str> = d["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h[0].as_str().unwrap())
            .collect();
        assert!(
            !names.contains(&"x-stilebase-origin"),
            "never sent to Stilebase"
        );
    }
    let a = &site.calls("/a")[0].headers;
    assert!(
        a.get("x-stilebase-origin").is_none(),
        "never sent to the site"
    );
    assert_eq!(
        a["x-forwarded-proto"], "http",
        "CloudFront's own header from a trusted peer"
    );
    assert_eq!(a["cloudfront-viewer-address"], "203.0.113.7:46532");
    let c = &site.calls("/c")[0].headers;
    assert!(
        c.get("cloudfront-viewer-address").is_none(),
        "a visitor's own, from an untrusted peer, is dropped"
    );
}

#[tokio::test]
async fn two_origin_secret_lines_never_count() {
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let more = [
        ("STILEBASE_ORIGIN_SECRETS", SECRET),
        ("STILEBASE_IP_HEADER", "x-forwarded-for"),
    ];
    let gate = gate_with(KEY, &api.url(), &site.url(), &more, std::future::pending()).await;
    let answer = raw(
        gate,
        format!(
            "GET /two HTTP/1.1\r\nhost: a\r\nx-stilebase-origin: {SECRET}\r\nx-stilebase-origin: x\r\nx-forwarded-for: 203.0.113.7\r\nconnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert_eq!(api.calls("/decide")[0].json()["client_ip"], "127.0.0.1");
}

#[tokio::test]
async fn forwarding_headers_a_visitor_writes_never_reach_the_site() {
    let site = site().await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    get(
        gate,
        "/f",
        &[
            ("x-forwarded-host", "evil.example"),
            ("forwarded", "host=evil.example"),
            ("x-forwarded-port", "1"),
        ],
    )
    .await;
    let sent = &site.calls("/f")[0].headers;
    assert!(
        sent.get("x-forwarded-host").is_none()
            && sent.get("forwarded").is_none()
            && sent.get("x-forwarded-port").is_none()
    );
    let trusting = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_TRUSTED_PROXIES", "127.0.0.1")],
        std::future::pending(),
    )
    .await;
    get(trusting, "/g", &[("x-forwarded-host", "shop.example.com")]).await;
    assert_eq!(
        site.calls("/g")[0].headers["x-forwarded-host"],
        "shop.example.com",
        "kept from the owner's proxy"
    );
}

#[tokio::test]
async fn the_health_port_answers_and_a_visitors_self_check_reaches_the_site() {
    let site = site().await;
    let (gate, health) = gate_and_health(
        "",
        &closed_port().await,
        &site.url(),
        &[],
        std::future::pending(),
    )
    .await;
    for path in [
        "/healthz/live",
        "/healthz/ready",
        "/healthz",
        "/healthz/upstream",
    ] {
        let got = get(health, path, &[]).await;
        assert_eq!(got.status, 200, "{path}");
        let body: Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(body["key"], "missing");
    }
    assert_eq!(get(health, "/other", &[]).await.status, 404);
    // the site's own /healthz stays the site's
    let got = get(gate, "/healthz", &[("stilebase-gate-self-check", "guess")]).await;
    assert_eq!((got.status, &got.body[..]), (200, &b"the page"[..]));
    assert!(site.calls("/healthz")[0]
        .headers
        .get("stilebase-gate-self-check")
        .is_none());

    std::env::set_var("STILEBASE_HEALTH_PORT", health.port().to_string());
    let codes = tokio::task::spawn_blocking(|| {
        let live = stilebase_gate::health::cli(&["--live".to_string()]);
        let upstream = stilebase_gate::health::cli(&["--upstream".to_string()]);
        let unknown = stilebase_gate::health::cli(&["--nonsense".to_string()]);
        (live, upstream, unknown)
    })
    .await
    .unwrap();
    std::env::remove_var("STILEBASE_HEALTH_PORT");
    assert_eq!(codes, (0, 0, 2));
}

#[tokio::test]
async fn the_health_cli_fails_without_a_gate() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let code = tokio::task::spawn_blocking(move || {
        stilebase_gate::health::ask(([127, 0, 0, 1], port).into(), "/healthz/live")
    })
    .await
    .unwrap();
    assert_eq!(code, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn draining_closes_connections_and_fails_readiness_only() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = site().await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (gate, health) = gate_and_health(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_DRAIN_IDLE_S", "1")],
        async move {
            let _ = stopped.await;
        },
    )
    .await;
    // a kept-alive connection, idle when the drain starts
    let mut idle = tokio::net::TcpStream::connect(gate).await.unwrap();
    idle.write_all(b"GET /k HTTP/1.1\r\nhost: a\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0u8; 15];
    idle.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"HTTP/1.1 200 OK");
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(get(health, "/healthz/ready", &[]).await.status, 503);
    assert_eq!(get(health, "/healthz/live", &[]).await.status, 200);
    let during = get(gate, "/during", &[]).await;
    assert_eq!(
        (during.status, header(&during, "connection")),
        (200, Some("close"))
    );
    // after the idle wait, the idle connection is closed and no new one is taken
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(4), idle.read_to_end(&mut rest)).await;
    assert!(closed.is_ok(), "the idle connection was closed");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(tokio::net::TcpStream::connect(gate).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_gate_drains_without_failing_its_checks() {
    let site = Fake::start(|_| {
        std::thread::sleep(Duration::from_millis(800));
        (200, vec![], b"done".to_vec())
    })
    .await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (gate, health) = gate_and_health("", &closed_port().await, &site.url(), &[], async move {
        let _ = stopped.await;
    })
    .await;
    let asking = tokio::spawn(async move { get(gate, "/slow", &[]).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(get(health, "/healthz/ready", &[]).await.status, 200);
    let got = asking.await.unwrap();
    assert_eq!(
        (got.status, header(&got, "connection")),
        (200, Some("close"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_kept_alive_connection_is_closed_after_the_idle_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = site().await;
    let gate = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_IDLE_TIMEOUT_S", "1")],
        std::future::pending(),
    )
    .await;
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    stream
        .write_all(b"GET /k HTTP/1.1\r\nhost: a\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0u8; 15];
    stream.read_exact(&mut first).await.unwrap();
    let started = std::time::Instant::now();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(4), stream.read_to_end(&mut rest))
        .await
        .expect("closed")
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(800),
        "kept for the idle timeout"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_file_filled_in_later_and_rotated_is_followed() {
    let other = "sbk_0123456789abcdef0123456789abcdef_".to_string() + &"c".repeat(64);
    let other_gateway = "01234567-89ab-cdef-0123-456789abcdef";
    let api = Fake::start(move |call| {
        if call.path.contains(other_gateway) {
            (401, vec![], b"{}".to_vec()) // the old key, rotated
        } else if call.path.ends_with("/settings") {
            json_answer(settings())
        } else {
            json_answer(json!({"action": "pass"}))
        }
    })
    .await;
    let dir = std::env::temp_dir().join(format!("stilebase-gate-key-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("key");
    let _ = std::fs::remove_file(&file);
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY_FILE", file.display().to_string()),
        ("STILEBASE_API_URL", api.url()),
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
    ]);
    let config = Config::from(|name| env.get(name).cloned()).unwrap();
    let gate = stilebase_gate::gate::Gate::start(config);
    let followed = Duration::from_millis(300);
    tokio::spawn(stilebase_gate::keys::follow(
        gate.clone(),
        Arc::new(stilebase_gate::keys::Reader::File(file.clone())),
        followed,
        followed * 2,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        gate.status().key,
        stilebase_gate::gate::KeyState::Missing,
        "no file yet"
    );

    std::fs::write(&file, format!("{other}\n")).unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        gate.status().key,
        stilebase_gate::gate::KeyState::Refused,
        "Stilebase refused it"
    );

    std::fs::write(&file, KEY).unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let status = gate.status();
    assert_eq!(status.key, stilebase_gate::gate::KeyState::Ok);
    assert!(status.connected, "settings loaded with the new key");
    assert!(!api
        .calls(&format!("/v1/gate/sites/{GATEWAY}/settings"))
        .is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_proxys_scheme_wins_over_a_visitors_cloudfront_header_and_a_cdns_passes_none_of_a_visitors_hosts(
) {
    let site = site().await;
    let trusting = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_TRUSTED_PROXIES", "127.0.0.1")],
        std::future::pending(),
    )
    .await;
    get(
        trusting,
        "/p",
        &[
            ("x-forwarded-proto", "https"),
            ("cloudfront-forwarded-proto", "http"),
        ],
    )
    .await;
    assert_eq!(
        site.calls("/p")[0].headers["x-forwarded-proto"],
        "https",
        "the owner's proxy's, not the visitor's"
    );

    let cdn = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_ORIGIN_SECRETS", SECRET)],
        std::future::pending(),
    )
    .await;
    get(
        cdn,
        "/q",
        &[
            ("x-stilebase-origin", SECRET),
            ("x-forwarded-host", "evil.example"),
            ("forwarded", "host=evil"),
        ],
    )
    .await;
    let sent = &site.calls("/q")[0].headers;
    assert!(sent.get("x-forwarded-host").is_none() && sent.get("forwarded").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_in_use_stays_through_a_failed_read_of_its_file() {
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let dir = std::env::temp_dir().join(format!("stilebase-gate-key-kept-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("key");
    std::fs::write(&file, KEY).unwrap();
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY_FILE", file.display().to_string()),
        ("STILEBASE_API_URL", api.url()),
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let every = Duration::from_millis(200);
    tokio::spawn(stilebase_gate::keys::follow(
        gate.clone(),
        Arc::new(stilebase_gate::keys::Reader::File(file.clone())),
        every,
        every,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(gate.status().connected);
    std::fs::write(&file, "").unwrap(); // rewritten in place: empty for a moment
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        gate.status().key,
        stilebase_gate::gate::KeyState::Ok,
        "kept"
    );
    assert!(gate.status().connected);
    std::fs::write(&file, KEY).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn cloudfronts_headers_through_the_owners_own_proxy_count_only_with_the_secret() {
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let more = [
        ("STILEBASE_ORIGIN_SECRETS", SECRET),
        ("STILEBASE_TRUSTED_PROXIES", "127.0.0.1"),
        ("STILEBASE_IP_HEADER", "CloudFront-Viewer-Address"),
    ];
    let gate = gate_with(KEY, &api.url(), &site.url(), &more, std::future::pending()).await;
    let forged = ("cloudfront-viewer-address", "198.51.100.1:1");
    get(
        gate,
        "/forged",
        &[forged, ("cloudfront-forwarded-proto", "http")],
    )
    .await;
    get(gate, "/cdn", &[forged, ("x-stilebase-origin", SECRET)]).await;
    let ips: Vec<Value> = api
        .calls("/decide")
        .iter()
        .map(|c| c.json()["client_ip"].clone())
        .collect();
    assert_eq!(
        ips,
        [Value::Null, json!("198.51.100.1")],
        "a visitor's through the load balancer, CloudFront's with the secret"
    );
    let forged_sent = &site.calls("/forged")[0].headers;
    assert!(
        forged_sent.get("cloudfront-viewer-address").is_none()
            && forged_sent.get("cloudfront-forwarded-proto").is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_client_holding_health_connections_never_keeps_the_checks_out_for_long() {
    let site = site().await;
    let (_gate, health) = gate_and_health(
        "",
        &closed_port().await,
        &site.url(),
        &[],
        std::future::pending(),
    )
    .await;
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(tokio::net::TcpStream::connect(health).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let refused = {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(health).await.unwrap();
        let _ = stream
            .write_all(b"GET /healthz/live HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n")
            .await;
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await; // closed, or reset
        String::from_utf8_lossy(&answer).into_owned()
    };
    assert!(
        refused.is_empty(),
        "a fifth from the same address is closed: {refused}"
    );
    // the idle ones are closed within the check's limit, and the checks answer again
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(get(health, "/healthz/live", &[]).await.status, 200);
    drop(held);
}

#[tokio::test]
async fn through_the_cdn_only_headers_it_sets_count_and_the_owners_proxy_keeps_its_own() {
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    // the CDN alone: a visitor's X-Real-IP is never read, and the site gets the connection's address in it
    let cdn = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[
            ("STILEBASE_ORIGIN_SECRETS", SECRET),
            ("STILEBASE_IP_HEADER", "x-real-ip"),
        ],
        std::future::pending(),
    )
    .await;
    get(
        cdn,
        "/r",
        &[
            ("x-stilebase-origin", SECRET),
            ("x-real-ip", "198.51.100.1"),
            ("true-client-ip", "198.51.100.2"),
        ],
    )
    .await;
    assert_eq!(api.calls("/decide")[0].json()["client_ip"], Value::Null);
    let sent = &site.calls("/r")[0].headers;
    assert_eq!(sent["x-real-ip"], "127.0.0.1");
    assert!(sent.get("true-client-ip").is_none());
    // the CDN through the owner's load balancer: the balancer's own headers stay
    let both = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[
            ("STILEBASE_ORIGIN_SECRETS", SECRET),
            ("STILEBASE_TRUSTED_PROXIES", "127.0.0.1"),
        ],
        std::future::pending(),
    )
    .await;
    get(
        both,
        "/s",
        &[
            ("x-stilebase-origin", SECRET),
            ("x-forwarded-port", "443"),
            ("x-real-ip", "203.0.113.5"),
        ],
    )
    .await;
    let sent = &site.calls("/s")[0].headers;
    assert_eq!(sent["x-forwarded-port"], "443");
    assert_eq!(sent["x-real-ip"], "203.0.113.5");
}

#[tokio::test]
async fn address_headers_a_visitor_writes_never_reach_the_site() {
    let site = site().await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    get(
        gate,
        "/v",
        &[
            ("x-real-ip", "127.0.0.1"),
            ("true-client-ip", "10.0.0.1"),
            ("cf-connecting-ip", "10.0.0.2"),
        ],
    )
    .await;
    let sent = &site.calls("/v")[0].headers;
    assert!(
        sent.get("x-real-ip").is_none()
            && sent.get("true-client-ip").is_none()
            && sent.get("cf-connecting-ip").is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_file_is_read_before_the_first_request() {
    let site = site().await;
    let api = stilebase(
        json!({"action": "respond", "status": 402, "body": "pay"}),
        json!({}),
    )
    .await;
    let dir = std::env::temp_dir().join(format!("stilebase-gate-key-first-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("key");
    std::fs::write(&file, KEY).unwrap();
    let path = file.display().to_string();
    let gate = gate_with(
        "",
        &api.url(),
        &site.url(),
        &[("STILEBASE_KEY_FILE", path.as_str())],
        std::future::pending(),
    )
    .await;
    let got = get(gate, "/listings/2", &[("user-agent", GPTBOT)]).await;
    assert_eq!(
        got.status, 402,
        "decided at once, never passed for want of the key"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rotated_key_keeps_its_settings_while_the_new_ones_cant_be_fetched() {
    let fetched = Arc::new(Mutex::new(0));
    let counting = fetched.clone();
    let api = Fake::start(move |call| {
        if call.path.ends_with("/settings") {
            let mut n = counting.lock().unwrap();
            *n += 1;
            if *n == 1 {
                json_answer(settings())
            } else {
                (500, vec![], vec![]) // Stilebase slow or failing just as the key is rotated
            }
        } else {
            json_answer(json!({"action": "respond", "status": 402, "body": "pay"}))
        }
    })
    .await;
    let dir = std::env::temp_dir().join(format!("stilebase-gate-rotate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("key");
    std::fs::write(&file, KEY).unwrap();
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY_FILE", file.display().to_string()),
        ("STILEBASE_API_URL", api.url()),
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let every = Duration::from_millis(200);
    tokio::spawn(stilebase_gate::keys::follow(
        gate.clone(),
        Arc::new(stilebase_gate::keys::Reader::File(file.clone())),
        every,
        every,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(gate.status().connected);
    // the same gateway, a new secret
    let rotated = format!("sbk_8f14e45fceea467a95751e2a5e4c8a01_{}", "d".repeat(64));
    std::fs::write(&file, rotated).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        *fetched.lock().unwrap() >= 2,
        "the new key's settings were asked for"
    );
    assert!(gate.status().connected, "the gateway's settings stayed");
    let request = stilebase_gate::protocol::GateRequest {
        method: "GET".into(),
        path: "/listings/2".into(),
        scheme: "https".into(),
        headers: vec![("user-agent".into(), GPTBOT.into())],
        ip: Some("203.0.113.9".into()),
        host: None,
    };
    let started = std::time::Instant::now();
    let check = gate.check(&request).await;
    assert!(
        matches!(check, stilebase_gate::gate::Check::Respond(ref r) if r.status == 402),
        "{check:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "no wait for settings"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn without_the_visitors_address_nothing_is_remembered() {
    let site = site().await;
    let api = stilebase(
        json!({"action": "pass", "remember": {"seconds": 60}}),
        json!({}),
    )
    .await;
    // through the CDN, an IP header only the owner's proxy sets: decide gets no address
    let more = [
        ("STILEBASE_ORIGIN_SECRETS", SECRET),
        ("STILEBASE_IP_HEADER", "x-real-ip"),
    ];
    let gate = gate_with(KEY, &api.url(), &site.url(), &more, std::future::pending()).await;
    for _ in 0..2 {
        get(
            gate,
            "/listings/2",
            &[
                ("x-stilebase-origin", SECRET),
                ("user-agent", "Mozilla/5.0"),
            ],
        )
        .await;
    }
    assert_eq!(
        api.calls("/decide").len(),
        2,
        "each asked: one person's pass is never everyone's"
    );
}

#[tokio::test]
async fn proxy_headers_spelled_with_underscores_or_named_by_others_never_reach_the_site() {
    let site = site().await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    let written = [
        ("x_real_ip", "10.0.0.1"),
        ("x_forwarded_host", "evil.example"),
        ("x_forwarded_for", "10.0.0.2"),
        ("cloudfront_viewer_address", "10.0.0.3:1"),
        ("x-client-ip", "10.0.0.4"),
        ("fastly-client-ip", "10.0.0.5"),
        ("x-forwarded-ssl", "on"),
        ("cloudfront-viewer-country", "US"),
    ];
    get(gate, "/u", &written).await;
    let sent = &site.calls("/u")[0].headers;
    for (name, _) in written {
        assert!(sent.get(name).is_none(), "{name} reached the site");
    }
}

// Install keys (SPEC section 11)

const INSTALL: &str = "sbi_6f1c2b3a4d5e4f608a7b9c0d1e2f3a4b_5b9e2f0c7a1d4e8b3c6f9a2d5e8b1c4f7a0d3e6b9c2f5a8d1e4b7c0f3a6d9e2b";
const INSTALL_ID: &str = "6f1c2b3a-4d5e-4f60-8a7b-9c0d1e2f3a4b";
const INSTALL_SECRET: &str =
    "sbisec_5b9e2f0c7a1d4e8b3c6f9a2d5e8b1c4f7a0d3e6b9c2f5a8d1e4b7c0f3a6d9e2b";
const KEY_B: &str = "sbk_c9f0f895fb984b919f7a3d0e6b2a4c11_a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const GATEWAY_B: &str = "c9f0f895-fb98-4b91-9f7a-3d0e6b2a4c11";

fn site_of(host: &str, gateway: &str, key: &str) -> Value {
    json!({"host": host, "gateway_id": gateway, "site_key": key})
}

/// A fake Stilebase for an install key: enroll answers from `enroll`; settings for any site; `decide` answers GPTBot
/// 402 with the deciding gateway in the body, and passes everyone else.
async fn install_api(enroll: impl Fn(&Call) -> Value + Send + Sync + 'static) -> Fake {
    Fake::start(move |call| {
        if call.path.ends_with("/enroll") {
            json_answer(enroll(call))
        } else if call.path.ends_with("/settings") {
            json_answer(settings())
        } else if call.path.ends_with("/decide") {
            let gateway = call.path.split('/').nth(4).unwrap_or_default().to_string();
            if String::from_utf8_lossy(&call.body).contains("GPTBot") {
                json_answer(json!({"action": "respond", "status": 402, "body": gateway}))
            } else {
                json_answer(json!({"action": "pass"}))
            }
        } else {
            json_answer(json!({}))
        }
    })
    .await
}

/// Whether a call was signed with `secret` (section 2).
fn signed_with(call: &Call, secret: &str) -> bool {
    let timestamp: u64 = call.headers["stilebase-timestamp"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let path = call.path.split('?').next().unwrap();
    let method = if call.path.ends_with("/settings") {
        "GET"
    } else {
        "POST"
    };
    let [_, signature] =
        stilebase_gate::signing::signed_headers(secret, timestamp, method, path, &call.body);
    call.headers["stilebase-signature"].to_str().unwrap() == signature.1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_key_with_its_domain_enrolls_proves_it_and_decides_with_that_sites_key() {
    let site = site().await;
    // ready for its own domain; the key's primary is another site, never taken
    let api = install_api(|_| {
        json!({"status": "ready", "retry_seconds": 3600, "gateway_id": GATEWAY, "site_key": KEY,
               "primary": site_of("other.example", GATEWAY_B, KEY_B)})
    })
    .await;
    let more = [("STILEBASE_DOMAIN", "Shop.Example.com")];
    let gate = gate_with(
        INSTALL,
        &api.url(),
        &site.url(),
        &more,
        std::future::pending(),
    )
    .await;
    // the very first request waits for the enroll call and the settings
    let first = get(gate, "/listings/2", &[("user-agent", GPTBOT)]).await;
    assert_eq!(
        (first.status, first.body.as_ref()),
        (402, GATEWAY.as_bytes())
    );
    let enroll = &api.calls("/enroll")[0];
    assert_eq!(enroll.path, format!("/v1/gate/keys/{INSTALL_ID}/enroll"));
    assert!(
        signed_with(enroll, INSTALL_SECRET),
        "signed with the install key's secret"
    );
    let sent = enroll.json();
    assert_eq!(
        (sent["host"].as_str(), sent["source"].as_str()),
        (Some("shop.example.com"), Some("domain"))
    );
    let nonce = sent["nonce"].as_str().unwrap();
    assert!(nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(sent.get("domains").is_none());
    // decided with the site key Stilebase handed back, the host reported with it
    let decide = &api.calls("/decide")[0];
    assert!(signed_with(
        decide,
        KEY.split('_')
            .next_back()
            .map(|s| format!("sbsec_{s}"))
            .unwrap()
            .as_str()
    ));
    assert_eq!(decide.json()["request"]["host"], "shop.example.com");
    assert!(!String::from_utf8_lossy(&decide.body).contains(INSTALL_SECRET));

    // the proof, answered by the gate itself, for any visitor's Host
    let n = "abc-123";
    let s = stilebase_gate::install::hmac_hex(
        INSTALL_SECRET,
        &format!("challenge:shop.example.com:{n}"),
    );
    let decides = api.calls("/decide").len();
    let proof = get(
        gate,
        &format!("/.well-known/stilebase-verify.txt?n={n}&s={s}"),
        &[("host", "anything.example")],
    )
    .await;
    assert_eq!(proof.status, 200);
    let expected =
        stilebase_gate::install::hmac_hex(INSTALL_SECRET, &format!("verify:shop.example.com:{n}"));
    assert_eq!(proof.body, format!("stilebase-verify={expected}"));
    assert_eq!(header(&proof, "cache-control"), Some("no-store"));
    assert_eq!(
        api.calls("/decide").len(),
        decides,
        "no call to Stilebase for the proof"
    );
    assert!(site.calls("stilebase-verify").is_empty());
    // a wrong one goes on to the site
    let wrong = get(
        gate,
        &format!(
            "/.well-known/stilebase-verify.txt?n={n}&s={}",
            "0".repeat(64)
        ),
        &[],
    )
    .await;
    assert_eq!(wrong.body, "the page");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_key_without_a_domain_decides_every_host_with_the_keys_primary() {
    let site = site().await;
    let api = install_api(|_| {
        json!({"status": "waiting", "retry_seconds": 600, "reason": "add it?",
               "primary": site_of("example.com", GATEWAY, KEY)})
    })
    .await;
    let gate = gate(INSTALL, &api.url(), &site.url()).await;
    let first = get(gate, "/a", &[("user-agent", GPTBOT)]).await;
    assert_eq!(
        (first.status, first.body.as_ref()),
        (402, GATEWAY.as_bytes())
    );
    let sent = api.calls("/enroll")[0].json();
    assert_eq!(
        (sent["host"].as_str(), sent["source"].as_str()),
        (Some("shop.example.com"), Some("request"))
    );
    // another Host picks nothing: still the primary, and no more enroll calls
    let other = get(
        gate,
        "/b",
        &[("user-agent", GPTBOT), ("host", "evil.example")],
    )
    .await;
    assert_eq!(
        (other.status, other.body.as_ref()),
        (402, GATEWAY.as_bytes())
    );
    assert_eq!(
        api.calls("/decide")[1].json()["request"]["host"],
        "evil.example"
    );
    assert_eq!(api.calls("/enroll").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_key_without_a_site_lets_everyone_through_and_asks_at_most_every_ten_seconds() {
    let site = site().await;
    let api =
        install_api(|_| json!({"status": "waiting", "retry_seconds": 600, "reason": "add it?"}))
            .await;
    let (gate, health) = gate_and_health(
        INSTALL,
        &api.url(),
        &site.url(),
        &[],
        std::future::pending(),
    )
    .await;
    let got = get(gate, "/a", &[("user-agent", GPTBOT)]).await;
    assert_eq!(got.body, "the page");
    for host in ["made-up-1.example", "made-up-2.example"] {
        get(gate, "/a", &[("user-agent", GPTBOT), ("host", host)]).await;
    }
    assert_eq!(
        api.calls("/enroll").len(),
        1,
        "one call, then at most one every 10 s"
    );
    assert!(api.calls("/decide").is_empty());
    let checks = get(health, "/healthz", &[]).await;
    let body: Value = serde_json::from_slice(&checks.body).unwrap();
    assert_eq!(
        (body["key"].as_str(), body["sites"].as_u64()),
        (Some("enrolling"), Some(0))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_domains_each_decided_with_their_own_site_and_others_pass_unreported() {
    let site = site().await;
    let api = install_api(|_| {
        json!({"status": "verifying", "retry_seconds": 3600,
               "sites": [site_of("shop.example.com", GATEWAY, KEY), site_of("b.example.com", GATEWAY_B, KEY_B)],
               "primary": site_of("primary.example", GATEWAY_B, KEY_B)})
    })
    .await;
    let more = [("STILEBASE_DOMAINS", "shop.example.com, b.example.com")];
    let gate = gate_with(
        INSTALL,
        &api.url(),
        &site.url(),
        &more,
        std::future::pending(),
    )
    .await;
    let a = get(gate, "/x", &[("user-agent", GPTBOT)]).await;
    assert_eq!((a.status, a.body.as_ref()), (402, GATEWAY.as_bytes()));
    let b = get(
        gate,
        "/x",
        &[("user-agent", GPTBOT), ("host", "www.b.example.com")],
    )
    .await;
    assert_eq!(
        (b.status, b.body.as_ref()),
        (402, GATEWAY_B.as_bytes()),
        "the www. twin is b's"
    );
    let other = get(
        gate,
        "/x",
        &[("user-agent", GPTBOT), ("host", "primary.example")],
    )
    .await;
    assert_eq!(
        other.body, "the page",
        "not listed: passes, never the key's primary"
    );
    // nor proved: a visitor picks the Host
    let n = "n1";
    let s = stilebase_gate::install::hmac_hex(
        INSTALL_SECRET,
        &format!("challenge:primary.example:{n}"),
    );
    let unlisted = format!("/.well-known/stilebase-verify.txt?n={n}&s={s}");
    assert_eq!(
        get(gate, &unlisted, &[("host", "primary.example")])
            .await
            .body,
        "the page"
    );
    let decides = api.calls("/decide");
    assert_eq!(decides.len(), 2);
    assert_eq!(decides[1].json()["request"]["host"], "b.example.com");
    let enrolls = api.calls("/enroll");
    assert_eq!(enrolls.len(), 1, "one call taught every listed site");
    let sent = enrolls[0].json();
    assert_eq!(
        sent["domains"],
        json!(["shop.example.com", "b.example.com"])
    );
    assert_eq!(
        (sent["host"].as_str(), sent["source"].as_str()),
        (Some("shop.example.com"), Some("domain"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_site_key_is_enrolled_again_and_the_new_key_used() {
    let site = site().await;
    let rotated = format!("sbk_8f14e45fceea467a95751e2a5e4c8a01_{}", "d".repeat(64));
    let rotated_secret = format!("sbsec_{}", "d".repeat(64));
    let enrolls = Arc::new(Mutex::new(0));
    let counting = enrolls.clone();
    let (first, second) = (KEY.to_string(), rotated.clone());
    let accepted = rotated_secret.clone();
    let api = Fake::start(move |call| {
        if call.path.ends_with("/enroll") {
            let mut n = counting.lock().unwrap();
            *n += 1;
            let key = if *n == 1 { &first } else { &second };
            json_answer(json!({"status": "ready", "retry_seconds": 3600, "gateway_id": GATEWAY, "site_key": key}))
        } else if call.path.ends_with("/settings") {
            json_answer(settings())
        } else if signed_with(call, &accepted) {
            json_answer(json!({"action": "respond", "status": 402, "body": "pay"}))
        } else {
            (401, vec![], b"{}".to_vec()) // the site's key was rotated
        }
    })
    .await;
    let more = [("STILEBASE_DOMAIN", "shop.example.com")];
    let gate = gate_with(
        INSTALL,
        &api.url(),
        &site.url(),
        &more,
        std::future::pending(),
    )
    .await;
    let refused = get(gate, "/a", &[("user-agent", GPTBOT)]).await;
    assert_eq!(refused.body, "the page", "refused: the request passes");
    // enroll calls are at most every 10 s
    tokio::time::sleep(Duration::from_millis(10_200)).await;
    get(gate, "/a", &[("user-agent", GPTBOT)]).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        *enrolls.lock().unwrap(),
        2,
        "enrolled again after the refusal"
    );
    let paid = get(gate, "/a", &[("user-agent", GPTBOT)]).await;
    assert_eq!(paid.status, 402, "decided with the new key");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_from_secrets_manager_read_and_followed() {
    let value = Arc::new(Mutex::new(Some(INSTALL.to_string())));
    let current = value.clone();
    let aws = Fake::start(move |call| {
        assert_eq!(
            call.headers["x-amz-target"],
            "secretsmanager.GetSecretValue"
        );
        assert!(call.headers.contains_key("authorization"), "signed");
        match current.lock().unwrap().clone() {
            Some(secret) => (
                200,
                vec![("content-type", "application/x-amz-json-1.1".into())],
                json!({"ARN": "arn", "Name": "key", "SecretString": secret})
                    .to_string()
                    .into_bytes(),
            ),
            None => (
                400,
                vec![("content-type", "application/x-amz-json-1.1".into())],
                json!({"__type": "ResourceNotFoundException", "message": "no"})
                    .to_string()
                    .into_bytes(),
            ),
        }
    })
    .await;
    let arn = "arn:aws:secretsmanager:us-east-1:123456789012:secret:stilebase-key-AbCdEf";
    let reader = stilebase_gate::secrets::SecretReader::for_tests(arn, &aws.url());
    assert!(matches!(reader.read().await.as_deref(), Ok(INSTALL)));
    assert_eq!(aws.calls("/")[0].json()["SecretId"], arn);
    *value.lock().unwrap() = None;
    let problem = reader.read().await.unwrap_err();
    assert!(
        problem.definite && problem.problem.contains("doesn't exist"),
        "{problem:?}"
    );

    // followed by the gate, rotated from an install key to a site key
    *value.lock().unwrap() = Some(INSTALL.to_string());
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
        ("STILEBASE_API_URL", "http://127.0.0.1:9".to_string()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let reader = Arc::new(stilebase_gate::keys::Reader::Secret(
        stilebase_gate::secrets::SecretReader::for_tests(arn, &aws.url()),
    ));
    let every = Duration::from_millis(200);
    tokio::spawn(stilebase_gate::keys::follow(
        gate.clone(),
        reader,
        every,
        every,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(gate.status().key, stilebase_gate::gate::KeyState::Enrolling);
    *value.lock().unwrap() = Some(KEY.to_string());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_ne!(
        gate.status().key,
        stilebase_gate::gate::KeyState::Enrolling,
        "the site key in use"
    );
    assert_eq!(gate.status().sites, 1);
}

fn agent_request() -> stilebase_gate::protocol::GateRequest {
    stilebase_gate::protocol::GateRequest {
        method: "GET".into(),
        path: "/listings/2".into(),
        scheme: "https".into(),
        headers: vec![("user-agent".into(), GPTBOT.into())],
        ip: Some("203.0.113.9".into()),
        host: None,
    }
}

fn is_402(check: &stilebase_gate::gate::Check) -> bool {
    matches!(check, stilebase_gate::gate::Check::Respond(r) if r.status == 402)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rotated_site_key_starts_with_the_breaker_closed() {
    let rotated_secret = format!("sbsec_{}", "d".repeat(64));
    let accepted = rotated_secret.clone();
    let api = Fake::start(move |call| {
        if call.path.ends_with("/settings") {
            json_answer(settings())
        } else if signed_with(call, &accepted) {
            json_answer(json!({"action": "respond", "status": 402, "body": "pay"}))
        } else {
            (401, vec![], b"{}".to_vec()) // the old key, rotated away
        }
    })
    .await;
    let dir = std::env::temp_dir().join(format!("stilebase-gate-breaker-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("key");
    std::fs::write(&file, KEY).unwrap();
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY_FILE", file.display().to_string()),
        ("STILEBASE_API_URL", api.url()),
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let reader = Arc::new(stilebase_gate::keys::Reader::File(file.clone()));
    stilebase_gate::keys::first_read(&gate, &reader).await;
    // the old key refused until the breaker opens
    for _ in 0..8 {
        assert!(!is_402(&gate.check(&agent_request()).await));
    }
    std::fs::write(
        &file,
        format!("sbk_8f14e45fceea467a95751e2a5e4c8a01_{}", "d".repeat(64)),
    )
    .unwrap();
    stilebase_gate::keys::first_read(&gate, &reader).await;
    assert!(
        is_402(&gate.check(&agent_request()).await),
        "decided with the new key at once"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secrets_manager_out_of_reach_never_drops_the_key_in_use() {
    let reachable = Arc::new(Mutex::new(true));
    let up = reachable.clone();
    let aws = Fake::start(move |_| {
        if *up.lock().unwrap() {
            (
                200,
                vec![("content-type", "application/x-amz-json-1.1".into())],
                json!({"SecretString": KEY}).to_string().into_bytes(),
            )
        } else {
            (503, vec![], b"unavailable".to_vec())
        }
    })
    .await;
    let arn = "arn:aws:secretsmanager:us-east-1:123456789012:secret:stilebase-key-AbCdEf";
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
        ("STILEBASE_API_URL", "http://127.0.0.1:9".to_string()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let reader = Arc::new(stilebase_gate::keys::Reader::Secret(
        stilebase_gate::secrets::SecretReader::for_tests(arn, &aws.url()),
    ));
    let every = Duration::from_millis(200);
    tokio::spawn(stilebase_gate::keys::follow(
        gate.clone(),
        reader,
        every,
        every,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(gate.status().sites, 1);
    *reachable.lock().unwrap() = false;
    // well past three failed reads (5 s apart)
    tokio::time::sleep(Duration::from_millis(12_000)).await;
    assert!(aws.calls("/").len() >= 3, "read again meanwhile");
    assert_ne!(
        gate.status().key,
        stilebase_gate::gate::KeyState::Missing,
        "the key in use stays"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_first_read_never_holds_the_health_checks_up() {
    let aws = Fake::start(|_| {
        std::thread::sleep(Duration::from_secs(6)); // Secrets Manager out of reach
        (503, vec![], vec![])
    })
    .await;
    // the SDK's own variables: its endpoint (only this test reads a secret through the configuration) and credentials
    std::env::set_var("AWS_ENDPOINT_URL_SECRETS_MANAGER", aws.url());
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDTEST");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret");
    let site = site().await;
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_UPSTREAM", site.url()),
        (
            "STILEBASE_KEY_SECRET_ARN",
            "arn:aws:secretsmanager:us-east-1:123456789012:secret:slow-AbCdEf".to_string(),
        ),
    ]);
    let config = Config::from(|name| env.get(name).cloned()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let health = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let health_addr = health.local_addr().unwrap();
    let started = std::time::Instant::now();
    tokio::spawn(proxy::run(
        listener,
        Some(health),
        config,
        std::future::pending(),
    ));
    let live = tokio::time::timeout(
        Duration::from_millis(1500),
        get(health_addr, "/healthz/live", &[]),
    )
    .await;
    assert_eq!(live.expect("answered before the key is read").status, 200);
    // requests wait for the first read at most 3 s, then pass while it goes on
    let page = get(addr, "/a", &[("user-agent", GPTBOT)]).await;
    assert_eq!(page.body, "the page");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(!aws.calls("/").is_empty(), "the secret was asked for");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_from_the_first_read_survives_a_failed_read_right_after() {
    let reads = Arc::new(Mutex::new(0));
    let counting = reads.clone();
    let aws = Fake::start(move |_| {
        let mut n = counting.lock().unwrap();
        *n += 1;
        if *n == 1 {
            (
                200,
                vec![("content-type", "application/x-amz-json-1.1".into())],
                json!({"SecretString": KEY}).to_string().into_bytes(),
            )
        } else {
            (503, vec![], b"unavailable".to_vec()) // a blip just after start
        }
    })
    .await;
    let arn = "arn:aws:secretsmanager:us-east-1:123456789012:secret:stilebase-key-AbCdEf";
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
        ("STILEBASE_API_URL", "http://127.0.0.1:9".to_string()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let reader = Arc::new(stilebase_gate::keys::Reader::Secret(
        stilebase_gate::secrets::SecretReader::for_tests(arn, &aws.url()),
    ));
    assert!(stilebase_gate::keys::first_read(&gate, &reader).await);
    let every = Duration::from_millis(200);
    tokio::spawn(stilebase_gate::keys::follow_from(
        gate.clone(),
        reader,
        every,
        every,
        true,
    ));
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(*reads.lock().unwrap() >= 2, "read again, and failed");
    assert_ne!(
        gate.status().key,
        stilebase_gate::gate::KeyState::Missing,
        "the key in use stays"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rotated_install_key_reports_its_host_again_at_once() {
    let site = site().await;
    let new_secret = format!("sbisec_{}", "e".repeat(64));
    let accepted = new_secret.clone();
    let api = Fake::start(move |call| {
        if call.path.ends_with("/enroll") {
            if signed_with(call, &accepted) {
                json_answer(
                    json!({"status": "waiting", "retry_seconds": 600, "reason": "add it?",
                                   "primary": site_of("example.com", GATEWAY, KEY)}),
                )
            } else {
                (401, vec![], b"{}".to_vec()) // the old secret, rotated away: no Retry-After, an hour's wait
            }
        } else if call.path.ends_with("/settings") {
            json_answer(settings())
        } else {
            json_answer(json!({"action": "respond", "status": 402, "body": "pay"}))
        }
    })
    .await;
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY", INSTALL.to_string()),
        ("STILEBASE_API_URL", api.url()),
        ("STILEBASE_UPSTREAM", site.url()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let mut request = agent_request();
    request.host = Some("shop.example.com".into());
    assert!(!is_402(&gate.check(&request).await), "refused: passes");
    assert_eq!(gate.status().key, stilebase_gate::gate::KeyState::Refused);
    // the owner rotates it: the same key, a new secret
    let rotated = format!("sbi_6f1c2b3a4d5e4f608a7b9c0d1e2f3a4b_{}", "e".repeat(64));
    gate.set_key(stilebase_gate::install::parse_key(&rotated));
    gate.check(&request).await; // reports its host again at once (in the background)
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        is_402(&gate.check(&request).await),
        "enrolled again, decided with the primary"
    );
    assert_eq!(api.calls("/enroll").len(), 2);
}

// ---- slice 4a: section 12 in full, protocol switches, the upstream's TLS name and headers ----

/// The gate in front of `upstream`, made to fail at `fault`.
async fn gate_failing(
    fault: stilebase_gate::config::Fault,
    api: &str,
    upstream: &str,
) -> SocketAddr {
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY", KEY.to_string()),
        ("STILEBASE_API_URL", api.to_string()),
        ("STILEBASE_UPSTREAM", upstream.to_string()),
        ("STILEBASE_UPSTREAM_TIMEOUT_MS", "2000".to_string()),
    ]);
    let mut config = Config::from(|name| env.get(name).cloned()).unwrap();
    config.fault = Some(fault);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(proxy::run(listener, None, config, std::future::pending()));
    addr
}

/// `got` is the conformance answer `name` of `proxy_answers` (or `answers_sent.gate_answers`): its status, body and
/// headers.
fn is_answer(got: &Got, name: &str) {
    let vectors: Value =
        serde_json::from_str(include_str!("../spec/conformance/vectors.json")).unwrap();
    let answer = vectors["proxy_answers"]
        .get(name)
        .or_else(|| vectors["answers_sent"]["gate_answers"].get(name))
        .unwrap_or_else(|| panic!("no answer {name}"));
    assert_eq!(
        got.status,
        answer["status"].as_u64().unwrap() as u16,
        "{name}"
    );
    assert_eq!(
        got.body,
        answer["body"].as_str().unwrap().as_bytes(),
        "{name}"
    );
    for (header_name, value) in answer["headers"].as_object().unwrap() {
        assert_eq!(
            header(got, header_name),
            value.as_str(),
            "{name}: {header_name}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_failure_is_answered_by_how_far_the_request_got() {
    use stilebase_gate::config::Fault;
    let paid = [("user-agent", GPTBOT), ("payment-signature", PAYMENT)];
    let hold = json!({"action": "pass", "settle_after": {"max_bytes": 1000}});
    // (where it fails, the answer without a payment (None: the page), with one, whether the site got the request)
    for (fault, unpaid, paid_answer, site_asked) in [
        // reading the request: 503, never sent around (a request made to fail the gate goes nowhere free)
        (
            Fault::Reading,
            Some("gate_failed"),
            "unknown_payment",
            false,
        ),
        // deciding, the gate's own code: 503, never passed (a request made to make it fail gets no page free)
        (
            Fault::Deciding,
            Some("gate_failed"),
            "unknown_payment",
            false,
        ),
        // between pass and sending: nothing reached the site, 502 sends it around; a payment's 503
        (
            Fault::AfterPass,
            Some("unreachable"),
            "unknown_payment",
            false,
        ),
        // settling, after the site got it (this Stilebase holds every answer): 503, never sent again
        (
            Fault::Settling,
            Some("gate_failed"),
            "unknown_payment",
            true,
        ),
    ] {
        let site = site().await;
        let api = stilebase(hold.clone(), json!({"action": "pass"})).await;
        let gate = gate_failing(fault, &api.url(), &site.url()).await;
        let got = get(gate, "/listings/2", &[("user-agent", "Mozilla/5.0")]).await;
        match unpaid {
            Some(answer) => is_answer(&got, answer),
            None => assert_eq!(
                (got.status, &got.body[..]),
                (200, &b"the page"[..]),
                "{fault:?}"
            ),
        }
        let site_got = !site.calls("/listings/2").is_empty();
        assert_eq!(site_got, unpaid.is_none() || site_asked, "{fault:?}");
        let got = get(gate, "/listings/3", &paid).await;
        is_answer(&got, paid_answer);
        assert_eq!(header(&got, "retry-after"), Some("5"), "{fault:?}");
        assert_eq!(
            !site.calls("/listings/3").is_empty(),
            site_asked,
            "{fault:?}"
        );
        assert!(api.calls("/settle").is_empty(), "{fault:?}: never settled");
    }
}

/// A site that switches to an echo protocol: its first request's head, then everything echoed back.
async fn echo_site() -> (String, Arc<Mutex<String>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let head = Arc::new(Mutex::new(String::new()));
    let seen = head.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                let head = String::from_utf8_lossy(&got).to_string();
                *seen.lock().unwrap() = head.to_lowercase();
                // the accept for the visitor's key; on /relayed, a 101 that isn't the switch asked for
                let key = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(n, _)| n.eq_ignore_ascii_case("sec-websocket-key"))
                            .map(|(_, v)| v)
                    })
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let accept = if head.contains("/relayed") {
                    "not-the-accept".to_string()
                } else {
                    websocket_accept(&key)
                };
                stream
                    .write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nX-Site: yes\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    if stream.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (format!("http://{addr}"), head)
}

/// `Sec-WebSocket-Accept` for `key` (RFC 6455 section 4.2.2).
fn websocket_accept(key: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(key.as_bytes());
    ctx.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let digest = ctx.finish();
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in digest.as_ref().chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                alphabet[(n >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

/// Asks `gate` to switch to WebSocket on /chat; the answer's head and the connection.
async fn ask_to_switch(gate: SocketAddr, extra: &str) -> (String, tokio::net::TcpStream) {
    ask_to_switch_at(gate, "/chat", extra).await
}

async fn ask_to_switch_at(
    gate: SocketAddr,
    path: &str,
    extra: &str,
) -> (String, tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: shop.example.com\r\nUser-Agent: Mozilla/5.0\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    let mut byte = [0u8; 1];
    while !got.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).await.unwrap() == 0 {
            break;
        }
        got.push(byte[0]);
    }
    (String::from_utf8_lossy(&got).to_lowercase(), stream)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_to_another_protocol_passes_and_both_sides_are_joined() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (site, head) = echo_site().await;
    let api = stilebase(
        json!({"action": "pass", "response_headers": {"x-a": "1"}}),
        json!({}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site).await;
    let (answer, mut stream) = ask_to_switch(gate, "").await;
    assert!(answer.starts_with("http/1.1 101"), "{answer}");
    assert!(
        answer.contains("upgrade: websocket") && answer.contains("x-a: 1"),
        "{answer}"
    );
    let sent = head.lock().unwrap().clone();
    assert!(
        sent.contains("upgrade: websocket") && sent.contains("connection: upgrade"),
        "{sent}"
    );
    stream.write_all(b"hello").await.unwrap();
    let mut back = [0u8; 5];
    stream.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"hello");
    assert_eq!(api.calls("/decide").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paid_switch_is_never_sent_and_stilebases_answer_stops_one() {
    let (site, head) = echo_site().await;
    let api = stilebase(
        json!({"action": "pass", "settle_after": {"max_bytes": 1000}}),
        json!({}),
    )
    .await;
    let gate = gate(KEY, &api.url(), &site).await;
    // decided first; held, it can't be: never sent, never settled, no retry
    let (answer, _) = ask_to_switch(gate, &format!("Payment-Signature: {PAYMENT}\r\n")).await;
    assert!(answer.starts_with("http/1.1 503"), "{answer}");
    assert!(!answer.contains("retry-after"), "{answer}");
    assert_eq!(api.calls("/decide").len(), 1);
    assert!(api.calls("/settle").is_empty());
    // Stilebase's own answer stops one, paid or not
    api.answer(|call| {
        if call.path.ends_with("/settings") {
            json_answer(settings())
        } else {
            json_answer(json!({"action": "respond", "status": 403, "body": "blocked"}))
        }
    });
    let (answer, _) = ask_to_switch(gate, &format!("Payment-Signature: {PAYMENT}\r\n")).await;
    assert!(answer.starts_with("http/1.1 403"), "{answer}");
    let (answer, _) = ask_to_switch(gate, "").await;
    assert!(answer.starts_with("http/1.1 403"), "{answer}");
    assert!(head.lock().unwrap().is_empty(), "the site never asked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paid_switch_through_a_gate_that_passes_everything_goes_on_without_its_payment() {
    let (site, head) = echo_site().await;
    let gate = gate_with(
        KEY,
        "http://127.0.0.1:9",
        &site,
        &[("STILEBASE_DISABLED", "1")],
        std::future::pending(),
    )
    .await;
    let (answer, _) = ask_to_switch(gate, &format!("Payment-Signature: {PAYMENT}\r\n")).await;
    assert!(answer.starts_with("http/1.1 101"), "{answer}");
    let sent = head.lock().unwrap().clone();
    assert!(!sent.contains("payment-signature"), "{sent}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_to_anything_but_websockets_goes_on_as_a_plain_request() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate(KEY, &api.url(), &site.url()).await;
    // h2c: HTTP/2 on the same connection would carry requests the gate never decides
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    stream
        .write_all(b"GET /robots.txt HTTP/1.1\r\nHost: shop.example.com\r\nUpgrade: h2c\r\nConnection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n")
        .await
        .unwrap();
    let mut got = vec![0u8; 512];
    let n = stream.read(&mut got).await.unwrap();
    let answer = String::from_utf8_lossy(&got[..n]).to_lowercase();
    assert!(answer.starts_with("http/1.1 200"), "{answer}");
    let call = &site.calls("/robots.txt")[0];
    assert!(call.headers.get("upgrade").is_none());
    assert!(call.headers.get("http2-settings").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switch_while_draining_keeps_its_connection_header() {
    let (site, _) = echo_site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let gate = gate_with(
        KEY,
        &api.url(),
        &site,
        &[("STILEBASE_DRAIN_IDLE_S", "3")],
        async move {
            let _ = stopped.await;
        },
    )
    .await;
    stop.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (answer, _) = ask_to_switch(gate, "").await;
    assert!(answer.starts_with("http/1.1 101"), "{answer}");
    assert!(
        answer.contains("connection: upgrade") && !answer.contains("close"),
        "{answer}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switched_connection_where_nothing_moves_is_closed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (site, _) = echo_site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate_with(
        KEY,
        &api.url(),
        &site,
        &[("STILEBASE_IDLE_TIMEOUT_S", "1")],
        std::future::pending(),
    )
    .await;
    let (_, mut stream) = ask_to_switch(gate, "").await;
    // moving keeps it open past the idle time
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(600)).await;
        stream.write_all(b"x").await.unwrap();
        let mut back = [0u8; 1];
        stream.read_exact(&mut back).await.unwrap();
    }
    // then quiet: closed
    let mut rest = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut rest)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{read:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_switched_connection_is_closed_when_the_drain_ends() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (site, _) = echo_site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let gate = gate_with(
        KEY,
        &api.url(),
        &site,
        &[("STILEBASE_PAID_BUDGET_MS", "500")],
        async move {
            let _ = stopped.await;
        },
    )
    .await;
    let (answer, mut stream) = ask_to_switch(gate, "").await;
    assert!(answer.starts_with("http/1.1 101"), "{answer}");
    let started = std::time::Instant::now();
    stop.send(()).unwrap();
    // still joined during the drain
    tokio::time::sleep(Duration::from_millis(300)).await;
    stream.write_all(b"ping").await.unwrap();
    let mut back = [0u8; 4];
    stream.read_exact(&mut back).await.unwrap();
    // closed when it ends (the paid budget and 5 s)
    let mut rest = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut rest)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{read:?}");
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_secs(8),
        "{took:?}"
    );
}

/// A TLS server that only reads the name each ClientHello asks for.
async fn tls_names() -> (u16, Arc<Mutex<Vec<Option<String>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let names = Arc::new(Mutex::new(Vec::new()));
    let seen = names.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let acceptor = tokio_rustls::LazyConfigAcceptor::new(
                    rustls::server::Acceptor::default(),
                    stream,
                );
                if let Ok(start) = acceptor.await {
                    let name = start.client_hello().server_name().map(str::to_string);
                    seen.lock().unwrap().push(name);
                }
            });
        }
    });
    (port, names)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_upstreams_tls_name_is_the_one_set() {
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    for (more, expected) in [
        (vec![], None),
        (
            vec![("STILEBASE_UPSTREAM_HOST", "shop.example.com")],
            Some("shop.example.com"),
        ),
        (
            vec![
                ("STILEBASE_UPSTREAM_HOST", "shop.example.com"),
                ("STILEBASE_UPSTREAM_TLS_NAME", "origin.example.net"),
            ],
            Some("origin.example.net"),
        ),
    ] {
        let (port, names) = tls_names().await;
        let gate = gate_with(
            KEY,
            &api.url(),
            &format!("https://127.0.0.1:{port}"),
            &more,
            std::future::pending(),
        )
        .await;
        // the handshake never finishes (no certificate): a 502 that sends it around
        let got = get(gate, "/a", &[]).await;
        assert_eq!(got.status, 502);
        assert_eq!(
            names.lock().unwrap().first().cloned().flatten().as_deref(),
            expected
        );
    }
}

#[tokio::test]
async fn the_owners_headers_go_to_the_site_over_the_visitors() {
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate_with(
        KEY,
        &api.url(),
        &site.url(),
        &[(
            "STILEBASE_UPSTREAM_HEADERS",
            "X-Origin-Secret: the owners\nX-Env: prod",
        )],
        std::future::pending(),
    )
    .await;
    get(
        gate,
        "/a",
        &[
            ("x-origin-secret", "a guess"),
            ("x_origin_secret", "another"),
        ],
    )
    .await;
    let call = &site.calls("/a")[0];
    let sent: Vec<&str> = call
        .headers
        .get_all("x-origin-secret")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(sent, ["the owners"]);
    assert!(call.headers.get("x_origin_secret").is_none());
    assert_eq!(call.headers["x-env"], "prod");
    // never to Stilebase
    let decided = api.calls("/decide")[0].json();
    assert!(!decided.to_string().contains("the owners"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_payment_settles_with_its_own_site_after_the_gate_moved_to_another() {
    let api = stilebase(
        json!({"action": "pass", "settle_after": {"max_bytes": 1000}}),
        json!({"action": "pass"}),
    )
    .await;
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_KEY", KEY.to_string()),
        ("STILEBASE_API_URL", api.url()),
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:9".to_string()),
    ]);
    let gate =
        stilebase_gate::gate::Gate::start(Config::from(|name| env.get(name).cloned()).unwrap());
    let mut request = agent_request();
    request
        .headers
        .push(("payment-signature".into(), PAYMENT.into()));
    let stilebase_gate::gate::Check::Pass {
        hold: Some(hold), ..
    } = gate.check(&request).await
    else {
        panic!("held");
    };
    // meanwhile the gate moves to another site
    let other = format!("sbk_6f1c2b3a4d5e4f608a7b9c0d1e2f3a4b_{}", "f".repeat(64));
    gate.set_key(stilebase_gate::install::parse_key(&other));
    gate.settle(hold, 200, b"the page").await;
    let settled = &api.calls("/settle")[0];
    assert!(
        settled.path.contains("8f14e45fceea467a95751e2a5e4c8a01") || settled.path.contains(GATEWAY),
        "{}",
        settled.path
    );
    let secret = format!("sbsec_{}", KEY.rsplit('_').next().unwrap());
    assert!(
        signed_with(settled, &secret),
        "signed with the site that decided it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_before_pass_is_never_sent_around() {
    // a crash where the flow hasn't passed yet: 503, never the 502 that sends it around
    let site = site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate_failing(stilebase_gate::config::Fault::Flow, &api.url(), &site.url()).await;
    let got = get(gate, "/listings/2", &[("user-agent", GPTBOT)]).await;
    is_answer(&got, "gate_failed");
    assert!(site.calls("/listings/2").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_101_that_isnt_the_websocket_switch_asked_for_is_never_joined() {
    let (site, _) = echo_site().await;
    let api = stilebase(json!({"action": "pass"}), json!({})).await;
    let gate = gate(KEY, &api.url(), &site).await;
    let (answer, _) = ask_to_switch_at(gate, "/relayed", "").await;
    assert!(answer.starts_with("http/1.1 503"), "{answer}");
    let (answer, _) = ask_to_switch(gate, "").await;
    assert!(answer.starts_with("http/1.1 101"), "{answer}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_101_to_a_paid_request_that_didnt_ask_is_the_payments_503() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (site, _) = echo_site().await;
    let gate = gate_with(
        KEY,
        "http://127.0.0.1:9",
        &site,
        &[("STILEBASE_DISABLED", "1")],
        std::future::pending(),
    )
    .await;
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /a HTTP/1.1\r\nHost: shop.example.com\r\nPayment-Signature: {PAYMENT}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut got = vec![0u8; 1024];
    let n = stream.read(&mut got).await.unwrap();
    let answer = String::from_utf8_lossy(&got[..n]);
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    assert!(
        answer.contains("payment_outcome_unknown")
            && answer.to_lowercase().contains("retry-after: 5"),
        "{answer}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_kept_alive_connection_never_keeps_a_request_out() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = Fake::start(|_| (200, vec![], b"the page".to_vec())).await;
    let gate = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[("STILEBASE_MAX_REQUESTS", "1")], // one request at once, four connections
        std::future::pending(),
    )
    .await;
    // a proxy's pooled connection: one request answered, then left open and idle
    let mut pooled = tokio::net::TcpStream::connect(gate).await.unwrap();
    pooled
        .write_all(b"GET /a HTTP/1.1\r\nhost: shop.example.com\r\n\r\n")
        .await
        .unwrap();
    let mut buffer = [0u8; 4096];
    let n = pooled.read(&mut buffer).await.unwrap();
    assert!(String::from_utf8_lossy(&buffer[..n]).starts_with("HTTP/1.1 200"));
    // the proxy's next request, on a new connection, is served at once (the idle one holds no turn)
    let mut fresh = tokio::net::TcpStream::connect(gate).await.unwrap();
    fresh
        .write_all(b"GET /b HTTP/1.1\r\nhost: shop.example.com\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), fresh.read_to_end(&mut answer))
        .await
        .expect("served at once, beside the idle connection")
        .unwrap();
    assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 200"));
    drop(pooled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn past_the_request_cap_a_request_waits_while_every_one_is_busy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = Fake::start(|call| {
        if call.path == "/slow" {
            std::thread::sleep(Duration::from_millis(800));
        }
        (200, vec![], b"the page".to_vec())
    })
    .await;
    let gate = gate_with(
        "",
        &closed_port().await,
        &site.url(),
        &[
            ("STILEBASE_MAX_REQUESTS", "1"),
            ("STILEBASE_UPSTREAM_TIMEOUT_MS", "5000"),
        ],
        std::future::pending(),
    )
    .await;
    // the one turn busy with a slow page
    let mut first = tokio::net::TcpStream::connect(gate).await.unwrap();
    first
        .write_all(b"GET /slow HTTP/1.1\r\nhost: shop.example.com\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let started = std::time::Instant::now();
    let mut second = tokio::net::TcpStream::connect(gate).await.unwrap();
    second
        .write_all(b"GET / HTTP/1.1\r\nhost: shop.example.com\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), second.read_to_end(&mut answer))
        .await
        .expect("served once the turn is free")
        .unwrap();
    assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 200"));
    // it waited for the slow page, never closed it
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    let mut slow = Vec::new();
    first.read_to_end(&mut slow).await.unwrap();
    assert!(String::from_utf8_lossy(&slow).starts_with("HTTP/1.1 200"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn many_requests_at_once_are_all_asked_about_none_passes_unasked() {
    let site = site().await;
    // a slow Stilebase, within the budget: every request waits for its own answer
    let api = Fake::start(|call| {
        if call.path.ends_with("/settings") {
            json_answer(settings())
        } else {
            std::thread::sleep(Duration::from_millis(300));
            json_answer(json!({"action": "respond", "status": 402, "body": "pay"}))
        }
    })
    .await;
    let gate = gate_with(KEY, &api.url(), &site.url(), &[], std::future::pending()).await;
    get(gate, "/warm-up", &[]).await;
    // 120 at once from one client (macOS queues 128 connections here; load.sh sends 1,000 at the image): all asked
    let mut asking = Vec::new();
    for n in 0..120 {
        asking.push(tokio::spawn(async move {
            get(gate, &format!("/page-{n}"), &[]).await.status
        }));
    }
    for one in asking {
        assert_eq!(one.await.unwrap(), 402);
    }
    // the breaker still closed: Stilebase answered every one
    assert_eq!(get(gate, "/after", &[]).await.status, 402);
}
#[tokio::test]
async fn headers_past_their_limit_are_431_and_never_reach_the_site() {
    let site = site().await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    let request = format!(
        "GET / HTTP/1.1\r\nhost: shop.example.com\r\nx-big: {}\r\nconnection: close\r\n\r\n",
        "a".repeat(4 * stilebase_gate::limits::MAX_HEADERS)
    );
    // the gate answers and closes while the headers are still coming: the rest of the write may be refused
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(gate).await.unwrap();
    let _ = stream.write_all(request.as_bytes()).await;
    let mut answer = vec![0; 64];
    let read = stream.read(&mut answer).await.unwrap_or(0);
    let answer = String::from_utf8_lossy(&answer[..read]).into_owned();
    assert!(answer.starts_with("HTTP/1.1 431"), "{answer}");
    assert!(site.calls("/").is_empty());
}

#[test]
fn the_connection_cap_must_be_a_number_in_range() {
    for bad in ["0", "-1", "lots", "1048577"] {
        let env: HashMap<&str, String> = HashMap::from([
            ("STILEBASE_UPSTREAM", "http://127.0.0.1:3000".to_string()),
            ("STILEBASE_MAX_REQUESTS", bad.to_string()),
        ]);
        assert!(
            Config::from(|name| env.get(name).cloned()).is_err(),
            "{bad}"
        );
    }
    let env: HashMap<&str, String> = HashMap::from([
        ("STILEBASE_UPSTREAM", "http://127.0.0.1:3000".to_string()),
        ("STILEBASE_MAX_REQUESTS", "2000".to_string()),
    ]);
    let config = Config::from(|name| env.get(name).cloned()).unwrap();
    assert_eq!(config.max_requests, Some(2000));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_every_place_busy_the_health_check_still_passes_and_counts_them() {
    use tokio::io::AsyncWriteExt;
    let site = Fake::start(|call| {
        if call.path == "/slow" {
            std::thread::sleep(Duration::from_millis(1500));
        }
        (200, vec![], b"the page".to_vec())
    })
    .await;
    let (gate, health) = gate_and_health(
        "",
        &closed_port().await,
        &site.url(),
        &[
            ("STILEBASE_MAX_REQUESTS", "1"),
            ("STILEBASE_UPSTREAM_TIMEOUT_MS", "5000"),
        ],
        std::future::pending(),
    )
    .await;
    let mut busy = tokio::net::TcpStream::connect(gate).await.unwrap();
    busy.write_all(b"GET /slow HTTP/1.1\r\nhost: shop.example.com\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let got = get(health, "/healthz", &[]).await;
    assert_eq!(got.status, 200, "{:?}", got.body);
    let body: Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(body["requests"], json!({"open": 1, "max": 1, "full": true}));
    // the number an autoscaler reads
    let metrics = get(health, "/metrics", &[]).await;
    assert_eq!(metrics.status, 200);
    let text = String::from_utf8(metrics.body.to_vec()).unwrap();
    assert!(text.contains("\nstilebase_gate_requests 1\n"), "{text}");
    assert!(text.contains("\nstilebase_gate_requests_max 1\n"), "{text}");
    assert!(
        text.contains("\nstilebase_gate_connections_max 4\n"),
        "{text}"
    );
    assert!(text.contains("\nstilebase_gate_websockets 0\n"), "{text}");
    drop(busy);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_websocket_keeps_its_turn_and_past_half_the_turns_a_switch_never_reaches_the_site() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (site, head) = echo_site().await;
    let gate = gate_with(
        "",
        &closed_port().await,
        &site,
        &[("STILEBASE_MAX_REQUESTS", "2")],
        std::future::pending(),
    )
    .await;
    // one WebSocket: half the places, joined in its own connection's place
    let (answer, mut joined) = ask_to_switch(gate, "").await;
    assert!(answer.starts_with("http/1.1 101"), "{answer}");
    joined.write_all(b"hello").await.unwrap();
    let mut back = [0u8; 5];
    joined.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"hello");
    // a second one is refused before the site sees it
    *head.lock().unwrap() = String::new();
    let (refused, _) = ask_to_switch_at(gate, "/second", "").await;
    assert!(refused.starts_with("http/1.1 503"), "{refused}");
    assert!(refused.contains("retry-after: 5"), "{refused}");
    assert!(head.lock().unwrap().is_empty());
    // a plain request still has the other place (this site answers every request with a switch, which the gate
    // refuses for one that didn't ask: answered, though)
    tokio::time::timeout(Duration::from_secs(5), get(gate, "/", &[]))
        .await
        .expect("a plain request served beside the WebSocket");
    // the WebSocket closed: its share is free again
    drop(joined);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (again, _) = ask_to_switch_at(gate, "/third", "").await;
    assert!(again.starts_with("http/1.1 101"), "{again}");
}

#[tokio::test]
async fn a_sites_answer_with_large_headers_still_goes_through() {
    let site = Fake::start(|_| {
        (
            200,
            vec![("x-large", "a".repeat(70 * 1024))],
            b"the page".to_vec(),
        )
    })
    .await;
    let gate = gate("", &closed_port().await, &site.url()).await;
    let got = get(gate, "/", &[]).await;
    assert_eq!((got.status, &got.body[..]), (200, &b"the page"[..]));
    assert_eq!(header(&got, "x-large").map(str::len), Some(70 * 1024));
}
