//! The proxy: every request is checked by the gate (`gate.rs`), then sent to the site (the upstream), held and settled,
//! or answered by the gate itself (spec/SPEC.md sections 6, 7, 10 and 12).

use std::convert::Infallible;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode, Uri, Version};
use http_body_util::{combinators::BoxBody, BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};

use crate::address::header_address;
use crate::config::{Config, Fault};
use crate::gate::{Check, Gate};
use crate::health::{self, Health, SELF_CHECK_HEADER};
use crate::keys;
use crate::limits;
use crate::places::{Place, Places, Turn, WebSocketShare};
use crate::protocol::{
    body_allowed, gate_failed, not_payable, unknown_payment, unreachable, GateRequest, Headers,
    Respond, UNKNOWN_RETRY,
};

type Body = BoxBody<Bytes, hyper::Error>;
type Connector = hyper_rustls::HttpsConnector<HttpConnector>;
type Upstream = Client<Timed, Sent>;

/// The header carrying the origin secret (`STILEBASE_ORIGIN_SECRETS`), added by the owner's CDN.
const ORIGIN_HEADER: &str = "x-stilebase-origin";
/// CloudFront's own headers, honoured only from a connection carrying the origin secret.
fn is_cdn_header(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("cloudfront-")
}

/// Where a connection's trust comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Trust {
    /// Carrying the origin secret: through the owner's CDN, which sets only its own `CloudFront-*` headers and appends
    /// the visitor to `X-Forwarded-For`.
    origin: bool,
    /// From `STILEBASE_TRUSTED_PROXIES`: the owner's own proxy, which sets the forwarding headers itself.
    proxy: bool,
}

/// Headers a proxy sets about the visitor (their address, the host and scheme they asked for): from anyone but the
/// owner's own proxy, a visitor's own.
const PROXY_HEADERS: [&str; 11] = [
    "x-real-ip",
    "true-client-ip",
    "cf-connecting-ip",
    "x-client-ip",
    "fastly-client-ip",
    "x-cluster-client-ip",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-ssl",
    "x-forwarded-scheme",
    "forwarded",
];

impl Trust {
    fn any(self) -> bool {
        self.origin || self.proxy
    }

    /// Whether the IP header `name` was set by whoever is trusted: CloudFront's own only through the CDN,
    /// `X-Forwarded-For` through either (each appends its own entry), any other only from the owner's proxy.
    fn reads(self, name: &str) -> bool {
        if is_cdn_header(name) {
            self.origin
        } else if name.eq_ignore_ascii_case("x-forwarded-for") {
            self.any()
        } else {
            self.proxy
        }
    }
}

/// Hop-by-hop headers: never passed on, either way.
const HOP_BY_HOP: [&str; 10] = [
    "connection",
    "http2-settings",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "proxy-authenticate",
    "proxy-authorization",
];
/// The payment headers: the gate holds and settles a payment; the site never sees one (section 12).
const PAYMENT_HEADERS: [&str; 2] = ["payment-signature", "x-payment"];

pub struct Proxy {
    config: Config,
    gate: Arc<Gate>,
    health: Arc<Health>,
    upstream: Upstream,
    /// The bytes of paid answers held at once, counted as they're read.
    holding: Arc<Semaphore>,
    /// Connections served at once (`STILEBASE_MAX_REQUESTS`, `limits.rs`), WebSockets included (`places.rs`).
    places: Arc<Places>,
    /// Connections switched to another protocol: told to close when the drain ends, counted until they do.
    switched: Switched,
}

/// What a connection, or a switched one, holds while it's open: the drain waits until none is.
#[derive(Clone)]
struct Open(#[allow(dead_code)] mpsc::Sender<()>);

#[derive(Clone)]
struct Switched {
    open: Open,
    close: watch::Receiver<bool>,
    /// A joined connection where nothing moved this long is closed (`STILEBASE_IDLE_TIMEOUT_S`).
    idle: Duration,
}

/// TCP keepalive on a connection: a peer gone without closing is noticed within minutes.
fn keep_alive(stream: &tokio::net::TcpStream) {
    let probes = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(15));
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&probes);
}

/// Copies one side of a joined connection to the other, noting each move; at its end, the other side's writing ends.
async fn pipe(
    mut from: impl tokio::io::AsyncRead + Unpin,
    mut to: impl tokio::io::AsyncWrite + Unpin,
    moved: Progress,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        moved.touch();
        // flushed each time: a TLS side keeps bytes it couldn't send yet until it's flushed
        if to.write_all(&buf[..n]).await.is_err() || to.flush().await.is_err() {
            break;
        }
        moved.touch();
    }
    let _ = to.shutdown().await;
}

/// Both sides of a switched connection joined until both end, nothing moves for `idle`, or `close` says so.
async fn join(
    visitor: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    site: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    idle: Duration,
    mut close: watch::Receiver<bool>,
) {
    let (visitor_reads, visitor_writes) = tokio::io::split(visitor);
    let (site_reads, site_writes) = tokio::io::split(site);
    let moved = Progress::now();
    let both = async {
        tokio::join!(
            pipe(visitor_reads, site_writes, moved.clone()),
            pipe(site_reads, visitor_writes, moved.clone())
        )
    };
    tokio::pin!(both);
    loop {
        let quiet_until = moved.last() + idle;
        tokio::select! {
            _ = &mut both => return,
            _ = close.wait_for(|c| *c) => return,
            () = tokio::time::sleep_until(quiet_until.into()) => {
                if moved.last() + idle <= Instant::now() {
                    return;
                }
            }
        }
    }
}

/// How far a request's flow got: what a failure inside it is answered by (section 12).
const DECIDING: u8 = 0;
const PASSED: u8 = 1;
const SENT: u8 = 2;

/// When the request last made progress towards the site: sent, or a piece of its body sent.
#[derive(Clone)]
struct Progress(Arc<Mutex<Instant>>);

impl Progress {
    fn now() -> Progress {
        Progress(Arc::new(Mutex::new(Instant::now())))
    }

    fn touch(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn last(&self) -> Instant {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The visitor's request body on its way to the site, its progress noted: the upstream timeout runs from the last
/// piece sent, so a long upload that keeps moving never times out, and one stalled on either side does.
pub struct Sent {
    inner: Incoming,
    progress: Progress,
}

impl hyper::body::Body for Sent {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if polled.is_ready() {
            self.progress.touch();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// A paid answer's body, keeping its room in the hold budget until it's sent or dropped.
struct Held {
    inner: Full<Bytes>,
    _room: Option<OwnedSemaphorePermit>,
}

impl hyper::body::Body for Held {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        Pin::new(&mut self.inner)
            .poll_frame(cx)
            .map_err(|never| match never {})
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// The connector with one limit on the whole connection (name, TCP and TLS): a site that never finishes connecting
/// is unreachable.
#[derive(Clone)]
pub struct Timed {
    inner: Connector,
    limit: Duration,
}

type Connecting = Pin<
    Box<
        dyn Future<
                Output = Result<
                    hyper_rustls::MaybeHttpsStream<TokioIo<tokio::net::TcpStream>>,
                    Box<dyn std::error::Error + Send + Sync>,
                >,
            > + Send,
    >,
>;

impl tower_service::Service<Uri> for Timed {
    type Response = hyper_rustls::MaybeHttpsStream<TokioIo<tokio::net::TcpStream>>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future = Connecting;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let connecting = self.inner.call(uri);
        let limit = self.limit;
        Box::pin(async move {
            match tokio::time::timeout(limit, connecting).await {
                Ok(connected) => connected,
                Err(_) => Err("connecting to the site took too long".into()),
            }
        })
    }
}

fn upstream_client(config: &Config) -> Upstream {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_keepalive(Some(Duration::from_secs(60)));
    http.set_connect_timeout(Some(config.connect_timeout));
    let mut builder = hyper_rustls::HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http();
    // the name sent in TLS and checked against the site's certificate, when it isn't the upstream's own host
    if let Some(name) = config
        .tls_name
        .clone()
        .and_then(|n| rustls::pki_types::ServerName::try_from(n).ok())
    {
        builder =
            builder.with_server_name_resolver(hyper_rustls::FixedServerNameResolver::new(name));
    }
    let https = Timed {
        inner: builder.enable_http1().wrap_connector(http),
        limit: config.connect_timeout,
    };
    // hyper retries a request only when it was never written to the connection (one the site closed as it was
    // picked): never twice to the site
    Client::builder(TokioExecutor::new())
        // below the keep-alive of common app servers (Node, uvicorn: 5 s), so the gate rarely picks a connection the
        // site is closing
        .pool_idle_timeout(Duration::from_secs(4))
        .pool_timer(TokioTimer::new())
        .build(https)
}

/// Runs the gate: the proxy on `listener`, the health checks on `health_listener` (their own thread), the heartbeat,
/// the key file; until `shutdown` resolves, then the drain.
pub async fn run(
    listener: TcpListener,
    health_listener: Option<std::net::TcpListener>,
    config: Config,
    shutdown: impl Future<Output = ()>,
) {
    start(listener, health_listener, config, shutdown, false).await;
}

/// `run`, with the watchdog when `STILEBASE_WATCHDOG_EXIT` asks for it: a loop stalled 10 s ends the process (the
/// binary's; never in tests).
pub async fn run_watched(
    listener: TcpListener,
    health_listener: Option<std::net::TcpListener>,
    config: Config,
    shutdown: impl Future<Output = ()>,
) {
    start(listener, health_listener, config, shutdown, true).await;
}

async fn start(
    listener: TcpListener,
    health_listener: Option<std::net::TcpListener>,
    config: Config,
    shutdown: impl Future<Output = ()>,
    watched: bool,
) {
    let health = Health::new();
    health.beat();
    if watched && config.watchdog_exit {
        health::start_watchdog(health.clone());
    }
    let gate = Gate::start(config.clone());
    // the heartbeat and the checks first: a slow first read of the key never looks like a stalled loop
    tokio::spawn(health::heartbeat(
        health.clone(),
        config.heartbeat_file.clone(),
    ));
    // the self-check's own way in: on loopback, never behind visitors waiting for a place (the old listener's address
    // where loopback can't be bound)
    let internal = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.ok();
    let self_check_address = internal
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .or_else(|| listener.local_addr().ok());
    if let (Some(proxy), Some(health_listener)) = (self_check_address, health_listener) {
        health::start_checks(
            health_listener,
            health::Checks {
                health: health.clone(),
                gate: gate.clone(),
                proxy,
                upstream: health::UpstreamTarget::of(&config),
            },
        );
    }
    if let (Some(source), false) = (config.key_source.clone(), config.disabled) {
        // read before the first request is taken, within a few seconds (the listener already queues connections):
        // none passes unasked for want of a key the file or secret holds, and a slow secret never holds the site up
        let reader = Arc::new(keys::Reader::new(&source).await);
        let in_use = tokio::time::timeout(keys::FIRST_READ, keys::first_read(&gate, &reader))
            .await
            .unwrap_or(false);
        tokio::spawn(keys::follow_from(
            gate.clone(),
            reader,
            keys::WITHOUT_KEY,
            keys::WITH_KEY,
            in_use,
        ));
    }
    if let Some(internal) = internal {
        tokio::spawn(serve_self_checks(internal, health.clone()));
    }
    health::sd_notify("READY=1");
    serve(listener, config, gate, health, shutdown).await;
}

/// Answers the health checks' self-check on the internal listener, on the proxy's own runtime: `204` with the token,
/// `404` otherwise; it never forwards anything.
async fn serve_self_checks(listener: TcpListener, health: Arc<Health>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let health = health.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            let own = request
                .headers()
                .get(SELF_CHECK_HEADER)
                .is_some_and(|token| health.is_self_check(token.as_bytes()));
            let mut response = Response::new(Full::new(Bytes::new()));
            *response.status_mut() = if own {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::NOT_FOUND
            };
            async move { Ok::<_, Infallible>(response) }
        });
        tokio::spawn(
            http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(2))
                .serve_connection(TokioIo::new(stream), service),
        );
    }
}

/// Serves the proxy on `listener` until `shutdown` resolves; then drains (the plan's section 2): the readiness checks
/// `503` (unless `drain_idle` is zero: a single gate), answers carry `Connection: close`, idle connections are left
/// `drain_idle` for the client to close, then the listener stops and requests under way finish within the paid budget.
async fn serve(
    listener: TcpListener,
    config: Config,
    gate: Arc<Gate>,
    health: Arc<Health>,
    shutdown: impl Future<Output = ()>,
) {
    if !config.ignored_proxies.is_empty() {
        gate.report(&format!(
            "STILEBASE_TRUSTED_PROXIES: left out (not an address, or a range too wide): {}",
            config.ignored_proxies.join(", ")
        ));
    }
    let units = config
        .hold_budget_bytes
        .clamp(1, Semaphore::MAX_PERMITS as u64);
    // each connection, and each switched one, holds a sender: the drain is over when the receiver hears none is left
    let (open, mut all_closed) = mpsc::channel::<()>(1);
    let (stopping, stop) = watch::channel(false);
    let (closing, close) = watch::channel(false);
    let proxy = Arc::new(Proxy {
        upstream: upstream_client(&config),
        holding: Arc::new(Semaphore::new(units as usize)),
        places: {
            let requests = config
                .max_requests
                .unwrap_or(limits::UNKNOWN_MEMORY_REQUESTS as usize);
            Places::new(requests, limits::connections_for(requests as u64) as usize)
        },
        switched: Switched {
            open: Open(open.clone()),
            close,
            idle: config.idle_timeout,
        },
        config,
        gate,
        health,
    });
    let _ = proxy.health.places.set(proxy.places.clone());
    let accept = |stream: tokio::net::TcpStream, peer: SocketAddr, place: Place| {
        let _ = stream.set_nodelay(true);
        keep_alive(&stream);
        let serving = proxy.clone();
        let place = Arc::new(Mutex::new(Some(place)));
        let kept = place.clone();
        let service = service_fn(move |mut request: Request<Incoming>| {
            let proxy = serving.clone();
            let place = place.clone();
            async move {
                // a turn once the headers are in: an idle connection holds none
                let turn = Arc::new(Mutex::new(Some(proxy.places.turn().await)));
                request.extensions_mut().insert(Owned {
                    place,
                    turn: turn.clone(),
                });
                let response = proxy.handle(request, peer).await;
                // given back once the answer has been sent (the body dropped), unless a WebSocket took it
                Ok::<_, Infallible>(response.map(|body| WithTurn { body, _turn: turn }.boxed()))
            }
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(proxy.config.idle_timeout)
            .max_buf_size(limits::MAX_HEADERS)
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades();
        let held = Open(open.clone());
        let mut stop = stop.clone();
        tokio::spawn(async move {
            let _held = held;
            // the place, unless a WebSocket took it over
            let _kept = kept;
            tokio::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                _ = stop.wait_for(|s| *s) => connection.as_mut().graceful_shutdown(),
            }
            let _ = connection.await;
        });
    };
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            (place, accepted) = place_then_accept(&proxy.places, &listener) => match accepted {
                Ok((stream, peer)) => accept(stream, peer, place),
                Err(error) => {
                    proxy.gate.report(&format!("accepting a connection failed: {error}"));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            () = &mut shutdown => break,
        }
    }
    health::sd_notify("STOPPING=1");
    let proxy_last = proxy.config.paid_budget + Duration::from_secs(5);
    let idle = proxy.config.drain_idle;
    proxy.health.closing.store(true, Ordering::Relaxed);
    if !idle.is_zero() {
        proxy.health.draining.store(true, Ordering::Relaxed);
        tracing::info!(
            "draining: idle connections are left {} s to close",
            idle.as_secs()
        );
        let until = tokio::time::sleep(idle);
        tokio::pin!(until);
        loop {
            tokio::select! {
                (place, accepted) = place_then_accept(&proxy.places, &listener) => match accepted {
                    Ok((stream, peer)) => accept(stream, peer, place),
                    Err(error) => {
                        proxy.gate.report(&format!("accepting a connection failed: {error}"));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                },
                () = &mut until => break,
            }
        }
    }
    drop(listener);
    tracing::info!("stopping: requests under way finish first");
    let _ = stopping.send(true);
    drop(open);
    let switched = proxy.switched.open.clone();
    drop(proxy);
    drop(switched);
    let last = proxy_last;
    if tokio::time::timeout(last, all_closed.recv()).await.is_err() {
        tracing::warn!("requests or switched connections still open when the drain ended: closed");
        let _ = closing.send(true);
        // they close at once on being told; a moment for them to go
        let _ = tokio::time::timeout(Duration::from_secs(1), all_closed.recv()).await;
    }
}

/// A place (waiting while every one is taken: new connections wait in the listener's queue), then the next
/// connection. Cancel-safe: a shutdown or drain racing it never drops an accepted connection.
async fn place_then_accept(
    places: &Arc<Places>,
    listener: &tokio::net::TcpListener,
) -> (Place, std::io::Result<(tokio::net::TcpStream, SocketAddr)>) {
    let place = places.take().await;
    (place, listener.accept().await)
}

/// A request's turn and its connection's place: a WebSocket takes both over.
#[derive(Clone)]
struct Owned {
    place: Arc<Mutex<Option<Place>>>,
    turn: Arc<Mutex<Option<Turn>>>,
}

/// An answer's body, holding its request's turn until it's sent (dropped).
struct WithTurn {
    body: Body,
    _turn: Arc<Mutex<Option<Turn>>>,
}

impl hyper::body::Body for WithTurn {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, hyper::Error>>> {
        std::pin::Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

/// A payment header, also as spelled with underscores (`X_Payment`), which many servers read as the same header.
fn payment_header(name: &str) -> bool {
    let name = name.replace('_', "-");
    PAYMENT_HEADERS.iter().any(|p| name.eq_ignore_ascii_case(p))
}

/// An abort of a paid request's handling when the request is dropped (its visitor gone) or its budget passes:
/// nothing is settled for an answer nobody will get.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The site's `502` and `504`, and Stilebase's, go out as `503`, so they never send a request around the gate
/// (section 12).
fn never_around(headers: &mut HeaderMap, status: StatusCode) -> StatusCode {
    if status == StatusCode::BAD_GATEWAY || status == StatusCode::GATEWAY_TIMEOUT {
        headers.insert(
            "x-stilebase-upstream-status",
            HeaderValue::from(status.as_u16()),
        );
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    status
}

/// Stilebase's `respond`, as a response. A header the server refuses is left out.
fn answered(answer: Respond) -> Response<Body> {
    let mut response = own(answer);
    let status = response.status();
    *response.status_mut() = never_around(response.headers_mut(), status);
    response
}

/// The gate's own answer, sent as it is (its `502` is the only one meaning "go around").
fn own(answer: Respond) -> Response<Body> {
    let mut response = Response::new(
        Full::new(Bytes::from(answer.body))
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() =
        StatusCode::from_u16(answer.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    for (name, value) in answer.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().append(name, value);
        }
    }
    response
}

/// A failure the request may pass around the gate after (it never reached the site), or the payment's `503`.
fn not_sent(paying: bool) -> Response<Body> {
    own(if paying {
        unknown_payment(UNKNOWN_RETRY)
    } else {
        unreachable()
    })
}

/// Too busy for this one (half the places are WebSockets): `503`, try again soon; never sent around the gate.
fn busy() -> Response<Body> {
    let mut response = failed(false);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    response
}

/// A failure after the site got the request, or one of the gate's own before `pass`: `503`, never resent.
fn failed(paying: bool) -> Response<Body> {
    own(if paying {
        unknown_payment(UNKNOWN_RETRY)
    } else {
        gate_failed()
    })
}

fn drop_hop_by_hop(headers: &mut HeaderMap) {
    let listed: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    for name in HOP_BY_HOP.iter().map(|n| n.to_string()).chain(listed) {
        headers.remove(name.as_str());
    }
}

/// Each header replaces any of the same name (section 10).
fn overlay(headers: &mut HeaderMap, overlay: &Headers) {
    for (name, value) in overlay {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
}

impl Proxy {
    async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        peer: SocketAddr,
    ) -> Response<Body> {
        // the health checks' own request isn't progress: it would keep an idle, wedged gate looking busy
        let own = request
            .headers()
            .get(SELF_CHECK_HEADER)
            .is_some_and(|token| self.health.is_self_check(token.as_bytes()));
        let mut response = self.clone().handle_one(request, peer).await;
        if !own {
            self.health.moved();
        }
        // a switch keeps its `Connection: upgrade` (a client fails one without it); the connection ends with the switch
        if self.health.closing.load(Ordering::Relaxed)
            && response.status() != StatusCode::SWITCHING_PROTOCOLS
        {
            response
                .headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        response
    }

    async fn handle_one(
        self: Arc<Self>,
        mut request: Request<Incoming>,
        peer: SocketAddr,
    ) -> Response<Body> {
        // the health checks' own request, answered here: the loop answers and the listener accepts
        let self_check = request
            .headers()
            .get(SELF_CHECK_HEADER)
            .map(|v| v.as_bytes().to_vec());
        request.headers_mut().remove(SELF_CHECK_HEADER);
        if self_check.is_some_and(|token| self.health.is_self_check(&token)) {
            let mut response = Response::new(
                Full::new(Bytes::new())
                    .map_err(|never| match never {})
                    .boxed(),
            );
            *response.status_mut() = StatusCode::NO_CONTENT;
            return response;
        }
        // reading the request: a failure here is answered 503, never sent around the gate (section 12)
        let read = std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.fail_at(Fault::Reading);
            let trusted = self.trusted(peer, request.headers());
            // the origin secret goes no further, whatever it says
            request.headers_mut().remove(ORIGIN_HEADER);
            let asked = self.gate_request(&request, peer, trusted);
            (trusted, asked)
        }));
        let Ok((trusted, asked)) = read else {
            self.gate
                .report("reading a request failed inside the gate: answered 503");
            let paid = request.headers().keys().any(|n| payment_header(n.as_str()));
            return failed(paid);
        };
        // whether it's paid as the gate reads it: the proxy and the gate never disagree
        let paying = asked.payment().is_some();
        let proxy = self.clone();
        let phase = Arc::new(AtomicU8::new(DECIDING));
        let reached = phase.clone();
        // A panic while handling one request is caught here and answered by how far it got, never left to end the
        // connection.
        let running = tokio::spawn(async move {
            proxy
                .flow(request, asked, paying, peer, trusted, reached)
                .await
        });
        if paying {
            // A paid request is answered within its budget, before anything in front gives up on it and goes around;
            // past it, or when its visitor goes, its handling stops: nothing is settled after the agent was told 503
            let _stop = AbortOnDrop(running.abort_handle());
            return match tokio::time::timeout(self.config.paid_budget, running).await {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => self.after_failure(&phase, true),
                Err(_) => {
                    self.gate.report(
                        "a paid request passed its time limit: 503, the payment's outcome unknown",
                    );
                    failed(true)
                }
            };
        }
        match running.await {
            Ok(response) => response,
            Err(_) => self.after_failure(&phase, false),
        }
    }

    /// The answer to a failure inside a request's flow, by how far it got: passed and not yet sent, a `502` that sends
    /// it around the gate (nothing reached the site); before pass or after sending, `503`. A paid one: `503` always.
    fn after_failure(&self, phase: &AtomicU8, paying: bool) -> Response<Body> {
        match phase.load(Ordering::SeqCst) {
            // passed, never sent: nothing reached the site, so going around repeats nothing
            PASSED => {
                self.gate
                    .report("handling a request failed inside the gate before the site got it");
                not_sent(paying)
            }
            // before pass (never around: a request made to make the gate fail gets no page), or after the site got
            // it (never twice)
            _ => {
                self.gate
                    .report("handling a request failed inside the gate: answered 503");
                failed(paying)
            }
        }
    }

    /// A failure a test asked for (`Config::fault`); nothing otherwise.
    fn fail_at(&self, fault: Fault) {
        if self.config.fault == Some(fault) {
            panic!("a failure made for a test: {fault:?}");
        }
    }

    /// Whether the connection is the owner's, and why: from one of their own proxies, or carrying the origin secret
    /// their CDN adds (compared in constant time). Only then are the IP header and the forwarding headers read.
    fn trusted(&self, peer: SocketAddr, headers: &HeaderMap) -> Trust {
        let given: Vec<&[u8]> = headers
            .get_all(ORIGIN_HEADER)
            .iter()
            .map(|v| v.as_bytes())
            .collect();
        // one line only: a visitor's own line next to the CDN's never counts
        let mut origin = false;
        if let [given] = given.as_slice() {
            for secret in &self.config.origin_secrets.0 {
                origin |= crate::signing::same_secret(given, secret.as_bytes());
            }
        }
        let address = peer.ip().to_canonical();
        let proxy = self
            .config
            .trusted_proxies
            .iter()
            .any(|n| n.contains(address));
        Trust { origin, proxy }
    }

    /// The visitor's address (section 4): the connection's, unless the connection is trusted; only then is the IP
    /// header read.
    fn client_ip(&self, headers: &HeaderMap, peer: SocketAddr, trust: Trust) -> Option<String> {
        if !trust.any() {
            return Some(peer.ip().to_canonical().to_string());
        }
        // only a header the trusted side sets: CloudFront's with its secret, others from the owner's own proxy
        if !trust.reads(&self.config.ip_header) {
            return None;
        }
        let lines: Vec<String> = headers
            .get_all(self.config.ip_header.as_str())
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect();
        if lines.is_empty() {
            return None;
        }
        header_address(
            Some(&lines.join(", ")),
            &self.config.ip_header,
            &self.config.trusted_proxies,
        )
    }

    fn gate_request(
        &self,
        request: &Request<Incoming>,
        peer: SocketAddr,
        trust: Trust,
    ) -> GateRequest {
        GateRequest {
            method: request.method().as_str().to_string(),
            path: request
                .uri()
                .path_and_query()
                .map_or("/", |p| p.as_str())
                .to_string(),
            scheme: "http".into(),
            headers: request
                .headers()
                .iter()
                .map(|(n, v)| {
                    (
                        n.as_str().to_string(),
                        String::from_utf8_lossy(v.as_bytes()).into_owned(),
                    )
                })
                .collect(),
            ip: self.client_ip(request.headers(), peer, trust),
            // the Host the visitor asked for (an absolute target's authority when there's none)
            host: request
                .headers()
                .get(http::header::HOST)
                .and_then(|h| h.to_str().ok())
                .map(str::to_string)
                .or_else(|| request.uri().authority().map(|a| a.as_str().to_string())),
        }
    }

    async fn flow(
        self: Arc<Self>,
        mut request: Request<Incoming>,
        asked: GateRequest,
        paying: bool,
        peer: SocketAddr,
        trusted_peer: Trust,
        phase: Arc<AtomicU8>,
    ) -> Response<Body> {
        self.fail_at(Fault::Flow);
        let switching = switch_asked(request.headers());
        // deciding in its own task: a failure of the gate's own code there is answered 503, never passed (it reads
        // what the visitor sent: a request made to make the gate fail never gets a page free); Stilebase's own
        // failures are answered inside `check`, where the request passes (section 6)
        let deciding = {
            let proxy = self.clone();
            tokio::spawn(async move {
                proxy.fail_at(Fault::Deciding);
                proxy.gate.check(&asked).await
            })
        };
        let _stop = AbortOnDrop(deciding.abort_handle());
        let (response_headers, hold) = match deciding.await {
            Ok(Check::Respond(answer)) => return answered(answer),
            Ok(Check::Pass {
                response_headers,
                hold,
            }) => (response_headers, hold),
            Err(_) => {
                self.gate
                    .report("deciding a request failed inside the gate: answered 503");
                return failed(paying);
            }
        };
        if switching.is_some() && hold.is_some() {
            // a paid switch to another protocol can't be held and settled: never sent, never charged
            return own(not_payable());
        }
        phase.store(PASSED, Ordering::SeqCst);
        self.fail_at(Fault::AfterPass);
        // a WebSocket keeps its request's turn and its connection's place; at most half the turns are WebSockets:
        // refused before the site sees it
        let joining = match &switching {
            Some(_) => match (
                self.places.websocket(),
                request.extensions().get::<Owned>().cloned(),
            ) {
                (Some(share), Some(owned)) => Some((share, owned)),
                _ => {
                    self.gate
                        .report("half the turns are WebSockets: a switch answered 503");
                    return busy();
                }
            },
            None => None,
        };
        let visitor_side = switching.as_ref().map(|_| hyper::upgrade::on(&mut request));
        let key = request.headers().get("sec-websocket-key").cloned();
        let progress = Progress::now();
        let Some(sent) = self.upstream_request(
            request,
            peer,
            trusted_peer,
            progress.clone(),
            switching.as_ref(),
        ) else {
            return not_sent(paying);
        };
        phase.store(SENT, Ordering::SeqCst);
        let asking = self.upstream.request(sent);
        tokio::pin!(asking);
        let timeout = self.config.upstream_timeout;
        // the site has `timeout` from the request's last progress (its last piece sent) to begin its answer
        let answer = loop {
            let until = progress.last() + timeout;
            tokio::select! {
                answer = &mut asking => break answer,
                () = tokio::time::sleep_until(until.into()) => {
                    if progress.last() + timeout <= Instant::now() {
                        self.gate.report("the site took the request but didn't answer in time");
                        return failed(paying);
                    }
                }
            }
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) if error.is_connect() => {
                self.gate.report("the site couldn't be reached");
                return not_sent(paying);
            }
            Err(_) => {
                self.gate
                    .report("the site took the request but failed before answering");
                return failed(paying);
            }
        };
        let mut answer = answer;
        if answer.status() == StatusCode::SWITCHING_PROTOCOLS {
            return match (visitor_side, hold) {
                // only a switch the site really made to WebSocket is joined: a 101 it merely relayed would leave a
                // tunnel to the site whose requests the gate never decides
                (Some(_), None) if !accepted_websocket(answer.headers(), key.as_ref()) => {
                    self.gate.report(
                        "the site answered 101 without switching to WebSocket: answered 503",
                    );
                    failed(paying)
                }
                (Some(visitor_side), None) => {
                    self.switch(visitor_side, &mut answer, &response_headers, joining)
                }
                // a switch the visitor didn't ask for (or a paid one, never sent): nothing to join
                (_, Some(_)) => own(not_payable()),
                (None, None) => {
                    self.gate.report(
                        "the site switched protocols on a request that didn't ask to: answered 503",
                    );
                    failed(paying)
                }
            };
        }
        let (mut parts, body) = answer.into_parts();
        drop_hop_by_hop(&mut parts.headers);
        overlay(&mut parts.headers, &response_headers);
        let Some(hold) = hold else {
            parts.status = never_around(&mut parts.headers, parts.status);
            return Response::from_parts(parts, body.boxed());
        };
        // the bytes held are counted against the hold budget as they're read, and kept until the answer is sent
        let limit = usize::try_from(hold.max_bytes).unwrap_or(usize::MAX);
        let mut reading = Limited::new(body, limit);
        let mut held = bytes::BytesMut::new();
        let mut room: Option<OwnedSemaphorePermit> = None;
        while let Some(frame) = reading.frame().await {
            let frame = match frame {
                Ok(frame) => frame,
                Err(error) if error.is::<LengthLimitError>() => return own(not_payable()),
                Err(_) => return own(unknown_payment(UNKNOWN_RETRY)),
            };
            let Ok(data) = frame.into_data() else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            let more = u32::try_from(data.len()).unwrap_or(u32::MAX);
            match self.holding.clone().try_acquire_many_owned(more) {
                Ok(permit) => match room.as_mut() {
                    Some(room) => room.merge(permit),
                    None => room = Some(permit),
                },
                Err(_) => {
                    self.gate
                        .report("the hold budget is in use: a paid request answered 503");
                    return own(unknown_payment(UNKNOWN_RETRY));
                }
            }
            held.extend_from_slice(&data);
        }
        let held = held.freeze();
        self.fail_at(Fault::Settling);
        let settled = match self.gate.settle(hold, parts.status.as_u16(), &held).await {
            Check::Respond(answer) => return answered(answer),
            Check::Pass {
                response_headers, ..
            } => response_headers,
        };
        overlay(&mut parts.headers, &settled);
        // nothing after the gate may keep a paid page with its receipt
        parts.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.status = never_around(&mut parts.headers, parts.status);
        let body = if body_allowed(parts.status.as_u16()) {
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(held.len()));
            held
        } else {
            Bytes::new()
        };
        Response::from_parts(
            parts,
            Held {
                inner: Full::new(body),
                _room: room,
            }
            .boxed(),
        )
    }

    /// The visitor's request as the site gets it: its raw target, hop-by-hop and payment headers dropped, the
    /// connection's address added to `X-Forwarded-For`, `X-Forwarded-Proto` kept as a trusted proxy set it (else the
    /// scheme Stilebase is told). None: it couldn't be built (it never reaches the site).
    fn upstream_request(
        &self,
        request: Request<Incoming>,
        peer: SocketAddr,
        trust: Trust,
        progress: Progress,
        switching: Option<&HeaderValue>,
    ) -> Option<Request<Sent>> {
        let (mut parts, body) = request.into_parts();
        let target = parts
            .uri
            .path_and_query()
            .map_or("/", |p| p.as_str())
            .to_string();
        let upstream = &self.config.upstream;
        parts.uri = Uri::builder()
            .scheme(upstream.scheme()?.clone())
            .authority(upstream.authority()?.clone())
            .path_and_query(target)
            .build()
            .ok()?;
        parts.version = Version::HTTP_11;
        let headers = &mut parts.headers;
        drop_hop_by_hop(headers);
        if let Some(protocol) = switching {
            // the switch the visitor asked for goes on to the site, its own hop-by-hop headers again
            headers.insert(header::UPGRADE, protocol.clone());
            headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        }
        let payments: Vec<HeaderName> = headers
            .keys()
            .filter(|name| payment_header(name.as_str()))
            .cloned()
            .collect();
        for name in payments {
            headers.remove(name);
        }
        if let Some(host) = &self.config.upstream_host {
            headers.insert(header::HOST, HeaderValue::from_str(host).ok()?);
        }
        let connection = peer.ip().to_canonical().to_string();
        // the lines as they came, bytes unchanged, then the connection's address; lines that can't be kept: only it
        let mut forwarded: Vec<u8> = Vec::new();
        for line in headers.get_all("x-forwarded-for") {
            forwarded.extend_from_slice(line.as_bytes());
            forwarded.extend_from_slice(b", ");
        }
        forwarded.extend_from_slice(connection.as_bytes());
        let forwarded = HeaderValue::from_bytes(&forwarded)
            .or_else(|_| HeaderValue::from_str(&connection))
            .ok()?;
        headers.insert("x-forwarded-for", forwarded);
        // address headers a visitor wrote never reach the site: the IP header the owner named becomes the
        // connection's address unless the trusted side set it; the others go unless the owner's proxy sent them
        let named = self.config.ip_header.as_str();
        if named != "x-forwarded-for" && !trust.reads(named) && !is_cdn_header(named) {
            if let (Ok(value), Ok(name)) = (
                HeaderValue::from_str(&connection),
                HeaderName::from_bytes(named.as_bytes()),
            ) {
                headers.insert(name, value);
            }
        }
        // what a visitor could write about themselves: the proxy's headers unless the owner's proxy sent them,
        // CloudFront's unless the CDN with its secret did, and any of these spelled with underscores (which servers
        // read as the dashed name, and no proxy sends)
        let written: Vec<HeaderName> = headers
            .keys()
            .filter(|name| {
                let spelled = name.as_str();
                let dashed = spelled.replace('_', "-");
                let proxy_header = PROXY_HEADERS.contains(&dashed.as_str()) && spelled != named;
                let cdn = is_cdn_header(&dashed);
                let ours =
                    dashed == named || dashed == "x-forwarded-for" || dashed == "x-forwarded-proto";
                (spelled.contains('_') && (proxy_header || cdn || ours))
                    || (proxy_header && !trust.proxy)
                    || (cdn && !trust.origin)
            })
            .cloned()
            .collect();
        for name in written {
            headers.remove(name);
        }
        // the scheme as a trusted peer said (CloudFront's own header, from the CDN that carries the secret; a proxy of
        // the owner's own passes on a visitor's); otherwise the scheme Stilebase is told (https unless
        // STILEBASE_ASSUME_HTTPS=0), never the gate's own listener's http
        let cdn = trust
            .origin
            .then(|| headers.get("cloudfront-forwarded-proto").cloned())
            .flatten();
        let proxy = trust
            .proxy
            .then(|| headers.get("x-forwarded-proto").cloned())
            .flatten();
        let said = cdn.or(proxy);
        let proto = said.unwrap_or_else(|| {
            HeaderValue::from_static(if self.config.assume_https {
                "https"
            } else {
                "http"
            })
        });
        headers.insert("x-forwarded-proto", proto);
        // the owner's own headers (an origin that checks a secret one), over any the visitor sent
        // any spelling of theirs with underscores, which many servers read as the same header, goes too
        for (name, value) in &self.config.upstream_headers.0 {
            let spelled: Vec<HeaderName> = headers
                .keys()
                .filter(|n| {
                    n.as_str().contains('_') && n.as_str().replace('_', "-") == name.as_str()
                })
                .cloned()
                .collect();
            for other in spelled {
                headers.remove(other);
            }
            headers.insert(name.clone(), value.clone());
        }
        Some(Request::from_parts(
            parts,
            Sent {
                inner: body,
                progress,
            },
        ))
    }

    /// The site's `101`: both sides switched and joined until either closes, or the drain ends.
    fn switch(
        &self,
        visitor_side: hyper::upgrade::OnUpgrade,
        answer: &mut Response<Incoming>,
        response_headers: &Headers,
        joining: Option<(WebSocketShare, Owned)>,
    ) -> Response<Body> {
        let site_side = hyper::upgrade::on(&mut *answer);
        let protocol = answer.headers().get(header::UPGRADE).cloned();
        let mut headers = answer.headers().clone();
        drop_hop_by_hop(&mut headers);
        overlay(&mut headers, response_headers);
        if let Some(protocol) = protocol {
            headers.insert(header::UPGRADE, protocol);
        }
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        // the joined connection keeps its request's turn and its HTTP connection's place while it's open
        let (share, place, turn) = match joining {
            Some((share, owned)) => {
                let place = owned.place.lock().unwrap_or_else(|e| e.into_inner()).take();
                let turn = owned.turn.lock().unwrap_or_else(|e| e.into_inner()).take();
                (Some(share), place, turn)
            }
            None => (None, None, None),
        };
        let switched = self.switched.clone();
        tokio::spawn(async move {
            let _open = switched.open;
            let _held = (share, place, turn);
            let (Ok(visitor), Ok(site)) = (visitor_side.await, site_side.await) else {
                return;
            };
            join(
                TokioIo::new(visitor),
                TokioIo::new(site),
                switched.idle,
                switched.close,
            )
            .await;
        });
        let mut response = Response::new(
            Full::new(Bytes::new())
                .map_err(|never| match never {})
                .boxed(),
        );
        *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        *response.headers_mut() = headers;
        response
    }
}

/// A WebSocket switch the request asks for (`Upgrade: websocket`, with `upgrade` among `Connection`'s tokens); None:
/// no switch. Only WebSockets are joined: a switch to another protocol is dropped and the request goes on as it is,
/// since a switch to HTTP/2 (`h2c`) would carry requests the gate never decides.
fn switch_asked(headers: &HeaderMap) -> Option<HeaderValue> {
    let asked = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
    let upgrades: Vec<&HeaderValue> = headers.get_all(header::UPGRADE).iter().collect();
    match upgrades.as_slice() {
        [one]
            if asked
                && one
                    .as_bytes()
                    .trim_ascii()
                    .eq_ignore_ascii_case(b"websocket") =>
        {
            Some(HeaderValue::from_static("websocket"))
        }
        _ => None,
    }
}

/// Whether the site's `101` is the WebSocket switch the visitor asked for (RFC 6455 section 4.2.2): `Upgrade:
/// websocket` and the `Sec-WebSocket-Accept` that answers the visitor's `Sec-WebSocket-Key`.
fn accepted_websocket(headers: &HeaderMap, key: Option<&HeaderValue>) -> bool {
    const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let upgraded = headers
        .get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().trim_ascii().eq_ignore_ascii_case(b"websocket"));
    let Some(key) = key else {
        return false;
    };
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(key.as_bytes().trim_ascii());
    ctx.update(GUID);
    let expected = base64_encode(ctx.finish().as_ref());
    let answered = headers
        .get("sec-websocket-accept")
        .is_some_and(|v| v.as_bytes().trim_ascii() == expected.as_bytes());
    upgraded && answered
}

/// Standard base64, with padding.
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_websocket_switch_is_checked_as_rfc_6455_says() {
        // RFC 6455 section 1.3's example
        let key = HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ==");
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(
            "sec-websocket-accept",
            HeaderValue::from_static("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        );
        assert!(accepted_websocket(&headers, Some(&key)));
        assert!(!accepted_websocket(&headers, None));
        assert!(!accepted_websocket(
            &headers,
            Some(&HeaderValue::from_static("another"))
        ));
        headers.insert(header::UPGRADE, HeaderValue::from_static("h2c"));
        assert!(!accepted_websocket(&headers, Some(&key)));
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
    }
}
