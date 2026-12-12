//! The proxy: every request is checked by the gate (`gate.rs`), then sent to the site (the upstream), held and settled,
//! or answered by the gate itself (spec/SPEC.md sections 6, 7, 10 and 12).

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode, Uri, Version};
use http_body_util::{combinators::BoxBody, BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as _, Frame, Incoming, SizeHint};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Semaphore};

use crate::address::header_address;
use crate::config::Config;
use crate::gate::{Check, Gate};
use crate::protocol::{
    body_allowed, gate_failed, not_payable, unknown_payment, unreachable, GateRequest, Headers,
    Respond, UNKNOWN_RETRY,
};

type Body = BoxBody<Bytes, hyper::Error>;
type Upstream = Client<hyper_rustls::HttpsConnector<HttpConnector>, Sent>;

/// A client connection idle this long is closed: above the keep-alive of anything in front (section 12's setups).
const IDLE_TIMEOUT: Duration = Duration::from_secs(150);
/// Hop-by-hop headers: never passed on, either way.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "proxy-authenticate",
];
/// The payment headers: the gate holds and settles a payment; the site never sees one (section 12).
const PAYMENT_HEADERS: [&str; 2] = ["payment-signature", "x-payment"];
/// The hold budget is counted in these.
const HOLD_UNIT: u64 = 1024;

pub struct Proxy {
    config: Config,
    gate: Arc<Gate>,
    upstream: Upstream,
    /// The bytes of paid answers held at once, in `HOLD_UNIT`s.
    holding: Arc<Semaphore>,
}

/// The visitor's request body on its way to the site: says when it's all been sent, so the upstream timeout counts
/// the site's time, never the visitor's upload.
pub struct Sent {
    inner: Incoming,
    done: Option<oneshot::Sender<()>>,
}

impl hyper::body::Body for Sent {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        let finished = match &polled {
            Poll::Ready(None | Some(Err(_))) => true,
            Poll::Ready(Some(Ok(_))) => self.inner.is_end_stream(),
            Poll::Pending => false,
        };
        if finished {
            self.done.take(); // dropping it tells the waiting side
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

fn upstream_client(config: &Config) -> Upstream {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_connect_timeout(Some(config.connect_timeout));
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    // hyper retries a request only when it was never written to the connection (one the site closed as it was
    // picked): never twice to the site
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(50))
        .pool_timer(TokioTimer::new())
        .build(https)
}

/// Serves the proxy on `listener` until `shutdown` resolves, then gives the requests under way `config.drain` to
/// finish.
pub async fn serve(listener: TcpListener, config: Config, shutdown: impl Future<Output = ()>) {
    let gate = Gate::start(config.clone());
    if !config.ignored_proxies.is_empty() {
        gate.report(&format!(
            "STILEBASE_TRUSTED_PROXIES: left out (not an address, or a range too wide): {}",
            config.ignored_proxies.join(", ")
        ));
    }
    let units = (config.hold_budget_bytes / HOLD_UNIT).clamp(1, Semaphore::MAX_PERMITS as u64);
    let proxy = Arc::new(Proxy {
        upstream: upstream_client(&config),
        holding: Arc::new(Semaphore::new(units as usize)),
        config,
        gate,
    });
    let graceful = GracefulShutdown::new();
    tokio::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    proxy.gate.report(&format!("accepting a connection failed: {error}"));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let _ = stream.set_nodelay(true);
        let serving = proxy.clone();
        let service = service_fn(move |request| {
            let proxy = serving.clone();
            async move { Ok::<_, Infallible>(proxy.handle(request, peer).await) }
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(IDLE_TIMEOUT)
            .serve_connection(TokioIo::new(stream), service);
        let watched = graceful.watch(connection);
        tokio::spawn(async move {
            let _ = watched.await;
        });
    }
    drop(listener);
    tracing::info!("stopping: requests under way finish first");
    if tokio::time::timeout(proxy.config.drain, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("requests still under way when the drain ended");
    }
}

fn has_payment(headers: &HeaderMap) -> bool {
    PAYMENT_HEADERS
        .iter()
        .flat_map(|name| headers.get_all(*name))
        .any(|v| !String::from_utf8_lossy(v.as_bytes()).trim().is_empty())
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
        let paying = has_payment(request.headers());
        let proxy = self.clone();
        // A panic while handling one request is caught here and answered, never left to end the connection.
        let running = tokio::spawn(async move { proxy.flow(request, peer).await });
        if paying {
            // A paid request is answered within its budget, before anything in front gives up on it and goes around.
            return match tokio::time::timeout(self.config.paid_budget, running).await {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => {
                    self.gate
                        .report("handling a request failed inside the gate: answered 503");
                    failed(true)
                }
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
            Err(_) => {
                self.gate
                    .report("handling a request failed inside the gate: answered 503");
                failed(false)
            }
        }
    }

    /// The visitor's address (section 4): the connection's, unless it comes from one of the owner's own proxies; only
    /// then is the IP header read.
    fn client_ip(&self, headers: &HeaderMap, peer: SocketAddr) -> Option<String> {
        let peer = peer.ip().to_canonical();
        if !self.config.trusted_proxies.iter().any(|n| n.contains(peer)) {
            return Some(peer.to_string());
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

    fn gate_request(&self, request: &Request<Incoming>, peer: SocketAddr) -> GateRequest {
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
            ip: self.client_ip(request.headers(), peer),
        }
    }

    async fn flow(&self, request: Request<Incoming>, peer: SocketAddr) -> Response<Body> {
        let paying = has_payment(request.headers());
        let asked = self.gate_request(&request, peer);
        let (response_headers, hold) = match self.gate.check(&asked).await {
            Check::Respond(answer) => return answered(answer),
            Check::Pass {
                response_headers,
                hold,
            } => (response_headers, hold),
        };
        // Room for the paid answer is taken before the site is asked: never a page served that can't be held.
        let held_room = match &hold {
            None => None,
            Some(hold) => {
                let units = hold.max_bytes.div_ceil(HOLD_UNIT).max(1);
                let units = u32::try_from(units).unwrap_or(u32::MAX);
                match self.holding.clone().try_acquire_many_owned(units) {
                    Ok(permit) => Some(permit),
                    Err(_) => {
                        self.gate
                            .report("the hold budget is in use: a paid request answered 503");
                        return own(unknown_payment(UNKNOWN_RETRY));
                    }
                }
            }
        };
        let (done, sent_all) = oneshot::channel();
        let Some(sent) = self.upstream_request(request, peer, done) else {
            return not_sent(paying);
        };
        let asking = self.upstream.request(sent);
        tokio::pin!(asking);
        let timeout = self.config.upstream_timeout;
        let answer = tokio::select! {
            answer = &mut asking => answer,
            () = async {
                let _ = sent_all.await;
                tokio::time::sleep(timeout).await;
            } => {
                self.gate.report("the site took the request but didn't answer in time");
                return failed(paying);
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
        let (mut parts, body) = answer.into_parts();
        drop_hop_by_hop(&mut parts.headers);
        overlay(&mut parts.headers, &response_headers);
        let Some(hold) = hold else {
            parts.status = never_around(&mut parts.headers, parts.status);
            return Response::from_parts(parts, body.boxed());
        };
        if parts.status == StatusCode::SWITCHING_PROTOCOLS {
            return own(not_payable());
        }
        let limit = usize::try_from(hold.max_bytes).unwrap_or(usize::MAX);
        let held = match Limited::new(body, limit).collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(error) if error.is::<LengthLimitError>() => return own(not_payable()),
            Err(_) => return own(unknown_payment(UNKNOWN_RETRY)),
        };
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
        drop(held_room);
        Response::from_parts(
            parts,
            Full::new(body).map_err(|never| match never {}).boxed(),
        )
    }

    /// The visitor's request as the site gets it: its raw target, hop-by-hop and payment headers dropped, the
    /// connection's address added to `X-Forwarded-For`, `X-Forwarded-Proto` kept as it came (else `http`, what the gate
    /// was spoken to in). None: it couldn't be built (it never reaches the site).
    fn upstream_request(
        &self,
        request: Request<Incoming>,
        peer: SocketAddr,
        done: oneshot::Sender<()>,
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
        for name in PAYMENT_HEADERS {
            headers.remove(name);
        }
        if let Some(host) = &self.config.upstream_host {
            headers.insert(header::HOST, HeaderValue::from_str(host).ok()?);
        }
        let connection = peer.ip().to_canonical().to_string();
        let forwarded: Vec<String> = headers
            .get_all("x-forwarded-for")
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .chain(std::iter::once(connection))
            .collect();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(&forwarded.join(", ")).ok()?,
        );
        if !headers.contains_key("x-forwarded-proto") {
            headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
        }
        let done = (!body.is_end_stream()).then_some(done);
        Some(Request::from_parts(parts, Sent { inner: body, done }))
    }
}
