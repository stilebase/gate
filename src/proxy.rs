//! The proxy: every request is checked by the gate (`gate.rs`), then sent to the site (the upstream), held and settled,
//! or answered by the gate itself (spec/SPEC.md sections 6, 7, 10 and 12).

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode, Uri, Version};
use http_body_util::{combinators::BoxBody, BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::TcpListener;

use crate::config::Config;
use crate::gate::{Check, Gate};
use crate::protocol::{
    body_allowed, gate_failed, not_payable, unknown_payment, unreachable, GateRequest, Headers,
    Respond, UNKNOWN_RETRY,
};

type Body = BoxBody<Bytes, hyper::Error>;
type Upstream = Client<hyper_rustls::HttpsConnector<HttpConnector>, Incoming>;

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

pub struct Proxy {
    config: Config,
    gate: Arc<Gate>,
    upstream: Upstream,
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
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(50))
        .pool_timer(TokioTimer::new())
        .retry_canceled_requests(false) // a request is sent to the site once
        .build(https)
}

/// Serves the proxy on `listener` until the process ends.
pub async fn serve(listener: TcpListener, config: Config) {
    let gate = Gate::start(config.clone());
    let proxy = Arc::new(Proxy {
        upstream: upstream_client(&config),
        config,
        gate,
    });
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                proxy
                    .gate
                    .report(&format!("accepting a connection failed: {error}"));
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let proxy = proxy.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let proxy = proxy.clone();
                async move { Ok::<_, Infallible>(proxy.handle(request, peer).await) }
            });
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(IDLE_TIMEOUT)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

fn has_payment(headers: &HeaderMap) -> bool {
    PAYMENT_HEADERS
        .iter()
        .flat_map(|name| headers.get_all(*name))
        .any(|v| !String::from_utf8_lossy(v.as_bytes()).trim().is_empty())
}

/// The gate's own answer, or Stilebase's `respond`, as a response. A header the server refuses is left out.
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

/// The site's `502` and `504` go out as `503`, so they never send a request around the gate (section 12).
fn site_status(headers: &mut HeaderMap, status: StatusCode) -> StatusCode {
    if status == StatusCode::BAD_GATEWAY || status == StatusCode::GATEWAY_TIMEOUT {
        headers.insert(
            "x-stilebase-upstream-status",
            HeaderValue::from(status.as_u16()),
        );
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    status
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
        match tokio::spawn(async move { proxy.flow(request, peer).await }).await {
            Ok(response) => response,
            Err(_) => {
                self.gate
                    .report("handling a request failed inside the gate: answered 503");
                failed(paying)
            }
        }
    }

    fn gate_request(request: &Request<Incoming>, peer: SocketAddr) -> GateRequest {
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
            ip: Some(peer.ip().to_canonical().to_string()),
        }
    }

    async fn flow(&self, request: Request<Incoming>, peer: SocketAddr) -> Response<Body> {
        let paying = has_payment(request.headers());
        let asked = Self::gate_request(&request, peer);
        match self.gate.check(&asked).await {
            Check::Respond(answer) => own(answer),
            Check::Pass {
                response_headers,
                hold,
            } => {
                let Some(sent) = self.upstream_request(request, peer) else {
                    return not_sent(paying);
                };
                let answer = match tokio::time::timeout(
                    self.config.upstream_timeout,
                    self.upstream.request(sent),
                )
                .await
                {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(error)) if error.is_connect() => {
                        self.gate.report("the site couldn't be reached");
                        return not_sent(paying);
                    }
                    Ok(Err(_)) | Err(_) => {
                        self.gate.report(
                            "the site took the request but didn't answer in time or failed",
                        );
                        return failed(paying);
                    }
                };
                let (mut parts, body) = answer.into_parts();
                drop_hop_by_hop(&mut parts.headers);
                overlay(&mut parts.headers, &response_headers);
                let Some(hold) = hold else {
                    parts.status = site_status(&mut parts.headers, parts.status);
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
                match self.gate.settle(hold, parts.status.as_u16(), &held).await {
                    Check::Respond(answer) => own(answer),
                    Check::Pass {
                        response_headers: settled,
                        ..
                    } => {
                        overlay(&mut parts.headers, &settled);
                        // nothing after the gate may keep a paid page with its receipt
                        parts.headers.insert(
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("private, no-store"),
                        );
                        parts.headers.remove(header::CONTENT_LENGTH);
                        parts.status = site_status(&mut parts.headers, parts.status);
                        let body = if body_allowed(parts.status.as_u16()) {
                            held
                        } else {
                            Bytes::new()
                        };
                        if body_allowed(parts.status.as_u16()) {
                            parts
                                .headers
                                .insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
                        }
                        Response::from_parts(
                            parts,
                            Full::new(body).map_err(|never| match never {}).boxed(),
                        )
                    }
                }
            }
        }
    }

    /// The visitor's request as the site gets it: its raw target, hop-by-hop and payment headers dropped, the visitor's
    /// address added to `X-Forwarded-For`. None: it couldn't be built (it never reaches the site).
    fn upstream_request(
        &self,
        request: Request<Incoming>,
        peer: SocketAddr,
    ) -> Option<Request<Incoming>> {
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
        let visitor = peer.ip().to_canonical().to_string();
        let forwarded: Vec<String> = headers
            .get_all("x-forwarded-for")
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .chain(std::iter::once(visitor))
            .collect();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(&forwarded.join(", ")).ok()?,
        );
        let proto = if self.config.assume_https {
            "https"
        } else {
            "http"
        };
        headers.insert("x-forwarded-proto", HeaderValue::from_static(proto));
        Some(Request::from_parts(parts, body))
    }
}
