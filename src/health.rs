//! Health (the plan's section 2): the event loop's heartbeat, the four checks on their own port and thread, the
//! watchdog that ends a stalled process, systemd's `sd_notify`, and `stilebase-gate health` for a container's check.

use std::convert::Infallible;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::gate::{Gate, KeyState, Reach};

/// A heartbeat older than this, with no answer finished in as long either: the loop is stalled (`/healthz/live` and
/// the readiness checks `503`). A late heartbeat alone is a busy loop, its timer queued behind the work.
const STALE: Duration = Duration::from_secs(5);
/// A busy loop's heartbeat later than this fails the readiness checks anyway: every request there waits as long, so a
/// load balancer should send them elsewhere (the watchdog's limit).
const BUSY_READY: Duration = Duration::from_secs(10);
/// A busy loop's heartbeat later than this fails `/healthz/live` anyway: answers trickling out of a runtime whose
/// other workers are stuck aren't a gate to keep.
const BUSY_LIVE: Duration = Duration::from_secs(60);
/// A heartbeat older than this: the watchdog ends the process.
pub const WATCHDOG: Duration = Duration::from_secs(10);
/// The header a self-check request carries, with the process's own token: answered by the proxy itself.
pub const SELF_CHECK_HEADER: &str = "stilebase-gate-self-check";
/// The upstream is connected to at most this often by the health thread.
const UPSTREAM_EVERY: Duration = Duration::from_secs(5);
/// Health connections open at once, at most, in all and from one address; and how long each may take to ask.
const CHECKS_AT_ONCE: usize = 256;
const CHECKS_PER_ADDRESS: usize = 4;
const CHECK_LIMIT: Duration = Duration::from_secs(2);
/// The upstream check fails after this many failures in a row.
const UPSTREAM_FAILURES: u32 = 3;

#[derive(Default)]
struct UpstreamCheck {
    at: Option<Instant>,
    failures: u32,
}

/// What the health checks read, shared by the proxy's runtime and the health thread.
pub struct Health {
    base: Instant,
    beat: AtomicU64,
    /// The readiness checks answer `503`: draining with an idle wait (several gates).
    pub draining: AtomicBool,
    /// Every answer carries `Connection: close`: draining.
    pub closing: AtomicBool,
    /// The self-check's token, random for each process.
    pub token: String,
    /// Answers finished, counted: a loop still finishing them isn't stalled, only busy. (Not connections accepted:
    /// they're accepted off the workers, so they'd count while every worker is stuck.)
    progress: AtomicU64,
    /// When an answer last finished, in milliseconds since `base` plus one (0: none yet).
    moved_at: AtomicU64,
    upstream: tokio::sync::Mutex<UpstreamCheck>,
    /// Requests in flight, connections open, WebSockets open: `/metrics`, for an autoscaler.
    load: [AtomicUsize; 3],
    /// When the process last ran out of open files (its ceiling, `limits.rs`), as `moved_at`.
    out_of_files_at: AtomicU64,
}

/// Requests Stilebase gave no usable decision for (unreachable, late, an error, the breaker open), since the gate
/// started: passed, or a payment's `503`. `/metrics`, for an alarm.
static UNDECIDED: AtomicU64 = AtomicU64::new(0);
/// Failures inside the gate's own code (panics, wherever they happen: `count_panics`), never the site's or
/// Stilebase's, since it started: what a bad release would raise. `/metrics`, for an alarm.
static INTERNAL_FAILURES: AtomicU64 = AtomicU64::new(0);

/// The most requests at once the gate holds (its memory and open files, logged at start; 0: not known). `/metrics`,
/// for an autoscaler that scales on a share of it.
static CEILING: AtomicU64 = AtomicU64::new(0);

/// The gate's ceiling, once set at start.
pub fn set_ceiling(requests: u64) {
    CEILING.store(requests, Ordering::Relaxed);
}

/// One request Stilebase gave no usable decision for.
pub fn undecided() {
    UNDECIDED.fetch_add(1, Ordering::Relaxed);
}

/// What's been counted: (undecided, internal failures).
pub fn counted() -> (u64, u64) {
    (
        UNDECIDED.load(Ordering::Relaxed),
        INTERNAL_FAILURES.load(Ordering::Relaxed),
    )
}

/// Counts every panic in the gate's own code (a request's task, a connection's, a background one) as an internal
/// failure, then reports it as before. Once per process; the gate's binary calls it at start.
pub fn count_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            INTERNAL_FAILURES.fetch_add(1, Ordering::Relaxed);
            report(info);
        }));
    });
}

/// What `/metrics` counts.
#[derive(Clone, Copy)]
pub enum Gauge {
    Requests = 0,
    Connections = 1,
    WebSockets = 2,
}

/// One counted in a [`Gauge`] while it's held.
pub struct Counted {
    health: Arc<Health>,
    gauge: Gauge,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.health.load[self.gauge as usize].fetch_sub(1, Ordering::Relaxed);
    }
}

impl Health {
    /// Counts one in `gauge` until the result is dropped.
    pub fn count(self: &Arc<Self>, gauge: Gauge) -> Counted {
        self.load[gauge as usize].fetch_add(1, Ordering::Relaxed);
        Counted {
            health: self.clone(),
            gauge,
        }
    }

    /// The process ran out of open files: the gate is at its ceiling (full, not broken).
    pub fn out_of_files(&self) {
        self.out_of_files_at
            .store(self.millis() + 1, Ordering::Relaxed);
    }

    /// At its ceiling within the last 3 s: a self-check that failed then says the gate is full, which more gates
    /// answer, not that it's broken (failing it would send every request around, not only those past the ceiling).
    pub fn full(&self) -> bool {
        let at = self.out_of_files_at.load(Ordering::Relaxed);
        at != 0 && self.millis() + 1 - at < 3000
    }

    fn millis(&self) -> u64 {
        u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX - 1)
    }

    /// The count in `gauge` now.
    pub fn now(&self, gauge: Gauge) -> usize {
        self.load[gauge as usize].load(Ordering::Relaxed)
    }

    pub fn new() -> Arc<Health> {
        let mut bytes = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .expect("the system's random numbers");
        let health = Health {
            base: Instant::now(),
            beat: AtomicU64::new(0),
            draining: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            token: hex::encode(bytes),
            progress: AtomicU64::new(0),
            moved_at: AtomicU64::new(0),
            upstream: tokio::sync::Mutex::default(),
            load: Default::default(),
            out_of_files_at: AtomicU64::new(0),
        };
        Arc::new(health)
    }

    /// A heartbeat `age` old (tests).
    #[cfg(test)]
    fn aged(age: Duration) -> Arc<Health> {
        let health = Health::new();
        let base = Instant::now().checked_sub(age).expect("a past instant");
        Arc::new(Health {
            base,
            beat: AtomicU64::new(0),
            draining: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            token: health.token.clone(),
            progress: AtomicU64::new(0),
            moved_at: AtomicU64::new(0),
            upstream: tokio::sync::Mutex::default(),
            load: Default::default(),
            out_of_files_at: AtomicU64::new(0),
        })
    }

    /// An answer finished.
    pub fn moved(&self) {
        self.progress.fetch_add(1, Ordering::Relaxed);
        let now = self.base.elapsed().as_millis() as u64;
        self.moved_at.store(now + 1, Ordering::Relaxed);
    }

    /// How long since an answer last finished; None: none yet.
    fn since_moved(&self) -> Option<Duration> {
        match self.moved_at.load(Ordering::Relaxed) {
            0 => None,
            at => Some(
                self.base
                    .elapsed()
                    .saturating_sub(Duration::from_millis(at - 1)),
            ),
        }
    }

    fn progress(&self) -> u64 {
        self.progress.load(Ordering::Relaxed)
    }

    /// The event loop is alive now.
    pub fn beat(&self) {
        let now = self.base.elapsed().as_millis() as u64;
        self.beat.store(now, Ordering::Relaxed);
    }

    /// How long since the last heartbeat.
    pub fn age(&self) -> Duration {
        let last = Duration::from_millis(self.beat.load(Ordering::Relaxed));
        self.base.elapsed().saturating_sub(last)
    }

    /// Not stalled: the heartbeat is recent, or the loop is late but still finishing answers (busy, as the watchdog
    /// sees it: it would be wrong to restart or take out a gate that is serving).
    fn fresh(&self, busy_limit: Duration) -> bool {
        let age = self.age();
        age < STALE || (age < busy_limit && self.since_moved().is_some_and(|since| since < STALE))
    }

    /// Whether `value` is this process's self-check token (compared in constant time).
    pub fn is_self_check(&self, value: &[u8]) -> bool {
        crate::signing::same_secret(value, self.token.as_bytes())
    }
}

/// Sends a message to systemd (`NOTIFY_SOCKET`): `READY=1`, `WATCHDOG=1`, `STOPPING=1`. Nothing without it.
pub fn sd_notify(message: &str) {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    // one socket for the process, opened at the first message: none needed later, when the gate may be out of
    // open files (systemd's watchdog would restart it)
    static SOCKET: std::sync::OnceLock<Option<std::os::unix::net::UnixDatagram>> =
        std::sync::OnceLock::new();
    let Some(socket) = SOCKET.get_or_init(|| std::os::unix::net::UnixDatagram::unbound().ok())
    else {
        return;
    };
    let path = path.to_string_lossy().into_owned();
    if let Some(name) = path.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            if let Ok(address) = std::os::unix::net::SocketAddr::from_abstract_name(name) {
                let _ = socket.send_to_addr(message.as_bytes(), &address);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = name;
        return;
    }
    let _ = socket.send_to(message.as_bytes(), path);
}

/// Rewrites the heartbeat file through the handle kept open, opening it when there's none (dropped after a failure).
fn write_heartbeat(
    open: &mut Option<std::fs::File>,
    path: &std::path::Path,
    text: &[u8],
) -> std::io::Result<()> {
    use std::os::unix::fs::{FileExt, MetadataExt};
    // the path now another file, or none (deleted, replaced): opened again, never written to a file no one reads
    let same = |file: &std::fs::File| match (file.metadata(), std::fs::metadata(path)) {
        (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
        _ => false,
    };
    if open.as_ref().is_some_and(|file| !same(file)) {
        *open = None;
    }
    if open.is_none() {
        *open = Some(
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?,
        );
    }
    let file = open.as_ref().expect("opened above");
    let written = file
        .write_all_at(text, 0)
        .and_then(|()| file.set_len(text.len() as u64));
    if written.is_err() {
        *open = None;
    }
    written
}

/// The event loop's heartbeat, every second while the runtime runs: the health checks' and the watchdog's, systemd's
/// `WATCHDOG=1`, and the heartbeat file's time.
pub async fn heartbeat(health: Arc<Health>, file: Option<PathBuf>) {
    let mut every = tokio::time::interval(Duration::from_secs(1));
    let mut written = true;
    // kept open and rewritten in place: no new file each second, which a gate out of open files couldn't open
    let mut open: Option<std::fs::File> = None;
    loop {
        every.tick().await;
        health.beat();
        sd_notify("WATCHDOG=1");
        if let Some(file) = &file {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            // said once when writing starts failing and once when it works again: a timer reading a stale file
            // restarts the gate, and the log says why
            match write_heartbeat(&mut open, file, format!("{now}\n").as_bytes()) {
                Ok(()) if !written => {
                    tracing::info!("STILEBASE_HEARTBEAT_FILE is written again");
                    written = true;
                }
                Err(error) if written => {
                    tracing::warn!("STILEBASE_HEARTBEAT_FILE can't be written ({error}): a timer reading it sees the gate as stalled");
                    written = false;
                }
                _ => {}
            }
        }
    }
}

/// The watchdog's count of how long it has itself seen the heartbeat missing. A gap between its own checks far
/// longer than its tick means the whole process was frozen (paused, the machine asleep): that time isn't the loop's,
/// and the count starts again.
struct Watch {
    tick: Duration,
    last: Instant,
    missing: Duration,
    progress: u64,
}

/// A heartbeat older than this is missing (it beats every second).
const MISSED: Duration = Duration::from_millis(1500);

impl Watch {
    fn new(tick: Duration, now: Instant) -> Watch {
        Watch {
            tick,
            last: now,
            missing: Duration::ZERO,
            progress: 0,
        }
    }

    /// Whether the loop has now been stalled `limit`, by what the watchdog saw: the heartbeat missing all that time
    /// and nothing moving either (no connection accepted, no answer finished). A loop that keeps answering is busy,
    /// its heartbeat queued behind the work, not stalled.
    fn observe(&mut self, now: Instant, age: Duration, progress: u64, limit: Duration) -> bool {
        let slept = now.saturating_duration_since(self.last);
        self.last = now;
        let moved = progress != self.progress;
        self.progress = progress;
        if slept > self.tick + Duration::from_secs(2) || moved {
            self.missing = Duration::ZERO;
            return false;
        }
        if age > MISSED {
            self.missing += slept;
        } else {
            self.missing = Duration::ZERO;
        }
        age > MISSED && self.missing + MISSED >= limit
    }
}

/// Watches the heartbeat from outside the runtime: once the loop has been stalled `limit` (as the watchdog saw it),
/// calls `stalled` (ending the process) and returns.
pub fn watchdog(health: Arc<Health>, limit: Duration, stalled: impl FnOnce()) {
    let tick = Duration::from_millis(250);
    let mut watch = Watch::new(tick, Instant::now());
    loop {
        std::thread::sleep(tick);
        if watch.observe(Instant::now(), health.age(), health.progress(), limit) {
            stalled();
            return;
        }
    }
}

/// Starts the watchdog thread: a loop stalled `WATCHDOG` ends the process, so whatever restarts it does.
pub fn start_watchdog(health: Arc<Health>) {
    std::thread::Builder::new()
        .name("watchdog".into())
        .spawn(move || {
            watchdog(health, WATCHDOG, || {
                eprintln!(
                    "stilebase-gate: the event loop stalled for 10 s: exiting to be restarted"
                );
                std::process::exit(70);
            })
        })
        .expect("the watchdog thread");
}

/// The address to reach a listener bound to `address` from the same host.
fn local(address: SocketAddr) -> SocketAddr {
    let ip = match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, address.port())
}

/// The proxy's own listener answers a self-check within 1 s: it can accept and its loop answers. Failing while the
/// process is out of open files, the gate is full, not broken: it passes ([`Health::full`]).
async fn self_check(proxy: SocketAddr, health: &Health) -> bool {
    let token = &health.token;
    let attempt = async {
        let mut stream = match TcpStream::connect(local(proxy)).await {
            Ok(stream) => stream,
            Err(error) => {
                if crate::limits::out_of_files(&error) {
                    health.out_of_files();
                }
                return None;
            }
        };
        let request = format!(
            "GET / HTTP/1.1\r\nhost: localhost\r\n{SELF_CHECK_HEADER}: {token}\r\nconnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut answer = [0u8; 12];
        stream.read_exact(&mut answer).await.ok()?;
        Some(&answer == b"HTTP/1.1 204")
    };
    tokio::time::timeout(Duration::from_secs(1), attempt)
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
        || health.full()
}

/// What the health checks need of the upstream: where it is, and the name its TLS is checked against.
#[derive(Clone)]
pub struct UpstreamTarget {
    pub host: String,
    pub port: u16,
    pub tls_name: Option<String>,
    pub timeout: Duration,
    /// How often it's connected to, at most.
    pub every: Duration,
}

impl UpstreamTarget {
    pub fn of(config: &crate::config::Config) -> UpstreamTarget {
        let upstream = &config.upstream;
        let https = upstream.scheme_str() == Some("https");
        let authority = upstream.authority().expect("checked at start");
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        // the name the proxy's own connections check the certificate against (STILEBASE_UPSTREAM_TLS_NAME, else
        // STILEBASE_UPSTREAM_HOST), else the upstream URL's host
        let tls_name = https.then(|| config.tls_name.clone().unwrap_or_else(|| host.clone()));
        UpstreamTarget {
            port: authority.port_u16().unwrap_or(if https { 443 } else { 80 }),
            host,
            tls_name,
            timeout: config.connect_timeout,
            every: UPSTREAM_EVERY,
        }
    }

    /// Connects to the upstream (TCP, and TLS when it's https) within the connect timeout. None: the gate itself was
    /// out of open files, which says nothing of the site.
    pub async fn reachable(&self) -> Option<bool> {
        let attempt = async {
            let stream = match TcpStream::connect((self.host.as_str(), self.port)).await {
                Ok(stream) => stream,
                Err(error) if crate::limits::out_of_files(&error) => return Err(()),
                Err(_) => return Ok(false),
            };
            let Some(name) = &self.tls_name else {
                return Ok(true);
            };
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            // ring's provider, as the proxy's own connections use (rustls marks it deprecated for lacking
            // post-quantum key exchange; the site's TLS is checked the way the proxy reaches it)
            #[allow(deprecated)]
            let tls = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let Ok(name) = rustls::pki_types::ServerName::try_from(name.clone()) else {
                return Ok(false);
            };
            Ok(tokio_rustls::TlsConnector::from(Arc::new(tls))
                .connect(name, stream)
                .await
                .is_ok())
        };
        // within the check's own limit, so an answer is always given
        let limit = self.timeout.min(CHECK_LIMIT - Duration::from_millis(500));
        match tokio::time::timeout(limit, attempt).await {
            Ok(Ok(reached)) => Some(reached),
            Ok(Err(())) => None,
            Err(_) => Some(false),
        }
    }
}

/// The health service's answers.
pub struct Checks {
    pub health: Arc<Health>,
    pub gate: Arc<Gate>,
    pub proxy: SocketAddr,
    pub upstream: UpstreamTarget,
}

impl Checks {
    async fn upstream_ok(&self) -> bool {
        let mut check = self.health.upstream.lock().await;
        if check
            .at
            .is_none_or(|at| at.elapsed() >= self.upstream.every)
        {
            check.at = Some(Instant::now());
            // counted before the attempt: one cut short (its caller gone, its connection closed) is a failure, never a
            // check skipped while the cache says the site is fine
            check.failures = check.failures.saturating_add(1);
            match self.upstream.reachable().await {
                Some(true) => check.failures = 0,
                // the gate's own lack of open files says nothing of the site: the last result stays
                None => {
                    self.health.out_of_files();
                    check.failures -= 1;
                }
                Some(false) => {}
            }
        }
        check.failures < UPSTREAM_FAILURES
    }

    /// The status and body for `path`; None: not a check.
    pub async fn answer(&self, path: &str) -> Option<(StatusCode, serde_json::Value)> {
        let fresh = self.health.fresh(BUSY_READY);
        let draining = self.health.draining.load(Ordering::Relaxed);
        let ok = match path {
            "/healthz/live" => self.health.fresh(BUSY_LIVE),
            "/healthz/ready" => fresh && !draining,
            "/healthz" => fresh && !draining && self_check(self.proxy, &self.health).await,
            "/healthz/upstream" => {
                fresh
                    && !draining
                    && self_check(self.proxy, &self.health).await
                    && self.upstream_ok().await
            }
            _ => return None,
        };
        let status = self.gate.status();
        let body = json!({
            "status": if ok { "ok" } else { "failing" },
            "draining": draining,
            "key": match status.key {
                KeyState::Missing => "missing",
                KeyState::Ok => "ok",
                KeyState::Enrolling => "enrolling",
                KeyState::Refused => "refused",
            },
            "sites": status.sites,
            "stilebase": match status.stilebase {
                Reach::Unknown => "unknown",
                Reach::Ok => "ok",
                Reach::Failing => "failing",
            },
            "connected": status.connected,
            "load": {
                "requests": self.health.now(Gauge::Requests),
                "connections": self.health.now(Gauge::Connections),
                "websockets": self.health.now(Gauge::WebSockets),
            },
            "version": crate::VERSION,
        });
        let code = if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        Some((code, body))
    }
}

/// The gate's load in Prometheus' text format, for an autoscaler (README, "Running more than one gate").
fn metrics(health: &Health) -> String {
    let mut out = String::new();
    for (name, help, gauge) in [
        (
            "stilebase_gate_requests",
            "Requests in flight.",
            Gauge::Requests,
        ),
        (
            "stilebase_gate_connections",
            "Connections open, idle kept-alive ones among them.",
            Gauge::Connections,
        ),
        (
            "stilebase_gate_websockets",
            "WebSockets open.",
            Gauge::WebSockets,
        ),
    ] {
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {}\n",
            health.now(gauge)
        ));
    }
    out.push_str(&format!(
        "# HELP stilebase_gate_ceiling The most requests at once the gate holds (0: not known).\n\
         # TYPE stilebase_gate_ceiling gauge\nstilebase_gate_ceiling {}\n",
        CEILING.load(Ordering::Relaxed)
    ));
    for (name, help, counter) in [
        (
            "stilebase_gate_undecided_total",
            "Requests Stilebase gave no usable decision for (passed, or a payment's 503).",
            &UNDECIDED,
        ),
        (
            "stilebase_gate_internal_failures_total",
            "Failures inside the gate's own code (never the site's or Stilebase's).",
            &INTERNAL_FAILURES,
        ),
    ] {
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} counter\n{name} {}\n",
            counter.load(Ordering::Relaxed)
        ));
    }
    out
}

async fn serve_check(checks: Arc<Checks>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    if request.uri().path() == "/metrics" {
        let mut response = Response::new(Full::new(Bytes::from(metrics(&checks.health))));
        response.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; version=0.0.4"),
        );
        response.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        return response;
    }
    let (status, body) = checks
        .answer(request.uri().path())
        .await
        .unwrap_or((StatusCode::NOT_FOUND, json!({"error": "not_found"})));
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    response.headers_mut().insert(
        http::header::CACHE_CONTROL,
        http::HeaderValue::from_static("no-store"),
    );
    response
}

/// A health connection's place: one of `CHECKS_AT_ONCE`, and of `CHECKS_PER_ADDRESS` for its address; given back
/// when dropped.
struct Admitted {
    _permit: tokio::sync::OwnedSemaphorePermit,
    per_address: Arc<std::sync::Mutex<Counts>>,
    from: IpAddr,
    public: bool,
}

/// Open health connections: by client, and from public addresses in all.
#[derive(Default)]
struct Counts {
    by_client: std::collections::HashMap<IpAddr, usize>,
    public: usize,
}

/// The places public addresses may take: the rest are kept for the load balancer's and orchestrator's own checks,
/// which come from private addresses.
const CHECKS_PUBLIC: usize = CHECKS_AT_ONCE * 3 / 4;

/// Who a connection counts against: an IPv6 address by its /64 (one client has a whole one), an IPv4 one as itself.
fn client_of(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(ip) => {
            let bits = u128::from(ip) & !((1u128 << 64) - 1);
            IpAddr::V6(Ipv6Addr::from(bits))
        }
        ip => ip,
    }
}

/// Whether `from` is a public address (not loopback, private, link-local or unique-local).
fn is_public(from: IpAddr) -> bool {
    match from.to_canonical() {
        IpAddr::V4(ip) => !(ip.is_loopback() || ip.is_private() || ip.is_link_local()),
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            !(ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80)
        }
    }
}

impl Admitted {
    fn new(
        open: &Arc<tokio::sync::Semaphore>,
        counts: &Arc<std::sync::Mutex<Counts>>,
        from: IpAddr,
    ) -> Option<Admitted> {
        let permit = open.clone().try_acquire_owned().ok()?;
        let client = client_of(from);
        let public = is_public(from);
        let mut held = counts.lock().unwrap_or_else(|e| e.into_inner());
        if public && held.public >= CHECKS_PUBLIC {
            return None;
        }
        let count = held.by_client.entry(client).or_insert(0);
        if *count >= CHECKS_PER_ADDRESS {
            return None;
        }
        *count += 1;
        if public {
            held.public += 1;
        }
        Some(Admitted {
            _permit: permit,
            per_address: counts.clone(),
            from: client,
            public,
        })
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut held = self.per_address.lock().unwrap_or_else(|e| e.into_inner());
        if self.public {
            held.public -= 1;
        }
        if let Some(count) = held.by_client.get_mut(&self.from) {
            *count -= 1;
            if *count == 0 {
                held.by_client.remove(&self.from);
            }
        }
    }
}

/// Serves the checks on `listener` from a thread and runtime of their own, so a busy or stalled proxy never stops
/// them answering. A spare file descriptor is kept, freed to accept when the process has run out.
pub fn start_checks(listener: std::net::TcpListener, checks: Checks) {
    let checks = Arc::new(checks);
    std::thread::Builder::new()
        .name("health".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the health runtime");
            runtime.block_on(async move {
                let _ = listener.set_nonblocking(true);
                let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                    return;
                };
                let open = Arc::new(tokio::sync::Semaphore::new(CHECKS_AT_ONCE));
                let per_address: Arc<std::sync::Mutex<Counts>> = Arc::default();
                // a descriptor held back: freed when the process has run out, so the next check is still taken
                let mut spare = std::fs::File::open("/").ok();
                loop {
                    let (stream, from) = match listener.accept().await {
                        Ok((stream, from)) => {
                            if spare.is_none() {
                                spare = std::fs::File::open("/").ok();
                            }
                            (stream, from.ip())
                        }
                        Err(_) => {
                            if spare.take().is_none() {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            continue;
                        }
                    };
                    // a few checks at a time, each with a short limit: the port never holds descriptors the proxy needs
                    // a few from each address: one client holding connections never keeps the others' checks out
                    let Some(permit) = Admitted::new(&open, &per_address, from) else {
                        drop(stream);
                        continue;
                    };
                    let checks = checks.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let service = service_fn(move |request| {
                            let checks = checks.clone();
                            async move { Ok::<_, Infallible>(serve_check(checks, request).await) }
                        });
                        let serving = http1::Builder::new()
                            .timer(hyper_util::rt::TokioTimer::new())
                            .header_read_timeout(CHECK_LIMIT)
                            .keep_alive(false)
                            .serve_connection(TokioIo::new(stream), service);
                        let _ = tokio::time::timeout(CHECK_LIMIT * 2, serving).await;
                    });
                }
            });
        })
        .expect("the health thread");
}

/// `stilebase-gate health [--live|--ready|--upstream]`: asks the running gate's health port on this host; exit code
/// 0 when it answers `200`.
pub fn cli(args: &[String]) -> i32 {
    let path = match args.first().map(String::as_str) {
        None | Some("--live") => "/healthz/live",
        Some("--ready") => "/healthz/ready",
        Some("--upstream") => "/healthz/upstream",
        Some("--all") => "/healthz",
        Some(other) => {
            eprintln!(
                "stilebase-gate health: unknown check {other} (--live, --ready, --all, --upstream)"
            );
            return 2;
        }
    };
    match checks_address() {
        Some(address) => ask(address, path),
        None => {
            eprintln!(
                "stilebase-gate health: the health checks are off (STILEBASE_HEALTH_PORT=off)"
            );
            1
        }
    }
}

/// Where this host reaches the health checks, from the gate's own settings; None: they're off.
pub fn checks_address() -> Option<SocketAddr> {
    let port_text = std::env::var("STILEBASE_HEALTH_PORT").unwrap_or_default();
    if port_text.trim().eq_ignore_ascii_case("off") {
        return None;
    }
    let port: u16 = port_text.trim().parse().unwrap_or(8081);
    // the address the checks listen on: STILEBASE_HEALTH_LISTEN, else STILEBASE_LISTEN's; reached from this host
    let ip = std::env::var("STILEBASE_HEALTH_LISTEN")
        .ok()
        .and_then(|l| l.trim().parse::<IpAddr>().ok())
        .or_else(|| {
            std::env::var("STILEBASE_LISTEN")
                .ok()
                .and_then(|l| l.trim().parse::<SocketAddr>().ok())
                .map(|l| l.ip())
        })
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    Some(local(SocketAddr::new(ip, port)))
}

/// Asks the health checks at `address` for `path`: 0 when they answer `200`, 1 otherwise.
pub fn ask(address: SocketAddr, path: &str) -> i32 {
    let ask = || -> Option<bool> {
        let mut stream =
            std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
        let request =
            format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).ok()?;
        let mut answer = [0u8; 12];
        stream.read_exact(&mut answer).ok()?;
        Some(&answer == b"HTTP/1.1 200")
    };
    match ask() {
        Some(true) => 0,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> Arc<Gate> {
        Gate::start(
            crate::config::Config::from(|name| {
                (name == "STILEBASE_UPSTREAM").then(|| "http://app".into())
            })
            .unwrap(),
        )
    }

    async fn checks(health: Arc<Health>, upstream_port: u16) -> Checks {
        // a proxy listener that answers the self-check as the proxy would
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = proxy.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = proxy.accept().await.unwrap();
                let mut read = [0u8; 512];
                let _ = stream.read(&mut read).await;
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
            }
        });
        Checks {
            health,
            gate: gate(),
            proxy: address,
            upstream: UpstreamTarget {
                host: "127.0.0.1".into(),
                port: upstream_port,
                tls_name: None,
                timeout: Duration::from_millis(300),
                every: Duration::ZERO,
            },
        }
    }

    #[tokio::test]
    async fn checks_answer_200_without_a_key_and_report_it_in_the_body() {
        let health = Health::new();
        health.beat();
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let checks = checks(health, site.local_addr().unwrap().port()).await;
        for path in [
            "/healthz/live",
            "/healthz/ready",
            "/healthz",
            "/healthz/upstream",
        ] {
            let (status, body) = checks.answer(path).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(body["key"], "missing");
            assert_eq!(body["connected"], false);
        }
        assert!(checks.answer("/other").await.is_none());
    }

    #[tokio::test]
    async fn a_stale_heartbeat_fails_every_check() {
        let checks = checks(Health::aged(Duration::from_secs(6)), 1).await;
        for path in ["/healthz/live", "/healthz/ready", "/healthz"] {
            assert_eq!(
                checks.answer(path).await.unwrap().0,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_late_heartbeat_with_answers_finishing_is_busy_not_stalled() {
        // overloaded: the heartbeat 6 s late, but an answer just finished
        let health = Health::aged(Duration::from_secs(6));
        health.moved();
        let busy = checks(health.clone(), 1).await;
        for path in ["/healthz/live", "/healthz/ready"] {
            assert_eq!(busy.answer(path).await.unwrap().0, StatusCode::OK, "{path}");
        }
        // the last answer finished as long ago as the heartbeat: stalled
        let stalled = Health::aged(Duration::from_secs(12));
        stalled.moved_at.store(1, Ordering::Relaxed); // at `base`, 12 s ago
        let frozen = checks(stalled, 1).await;
        for path in ["/healthz/live", "/healthz/ready"] {
            assert_eq!(
                frozen.answer(path).await.unwrap().0,
                StatusCode::SERVICE_UNAVAILABLE,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_busy_gate_too_late_leaves_rotation_and_far_too_late_is_stalled() {
        // 20 s late, still answering: out of rotation, still live
        let late = Health::aged(Duration::from_secs(20));
        late.moved();
        let late = checks(late, 1).await;
        assert_eq!(
            late.answer("/healthz/live").await.unwrap().0,
            StatusCode::OK
        );
        assert_eq!(
            late.answer("/healthz/ready").await.unwrap().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // 70 s late, a trickle of answers: stalled
        let wedged = Health::aged(Duration::from_secs(70));
        wedged.moved();
        let wedged = checks(wedged, 1).await;
        assert_eq!(
            wedged.answer("/healthz/live").await.unwrap().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn draining_fails_readiness_but_never_liveness() {
        let health = Health::new();
        health.beat();
        health.draining.store(true, Ordering::Relaxed);
        let checks = checks(health, 1).await;
        assert_eq!(
            checks.answer("/healthz/live").await.unwrap().0,
            StatusCode::OK
        );
        assert_eq!(
            checks.answer("/healthz/ready").await.unwrap().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            checks.answer("/healthz").await.unwrap().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn the_upstream_check_fails_after_three_failures_and_recovers_by_itself() {
        let site = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = site.local_addr().unwrap().port();
        drop(site);
        let health = Health::new();
        health.beat();
        let checks = checks(health, port).await;
        let statuses = [
            checks.answer("/healthz/upstream").await.unwrap().0,
            checks.answer("/healthz/upstream").await.unwrap().0,
            checks.answer("/healthz/upstream").await.unwrap().0,
        ];
        assert_eq!(
            statuses,
            [
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::SERVICE_UNAVAILABLE
            ]
        );
        assert_eq!(
            checks.answer("/healthz").await.unwrap().0,
            StatusCode::OK,
            "only the upstream check"
        );
        let _back = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        assert_eq!(
            checks.answer("/healthz/upstream").await.unwrap().0,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn an_upstream_check_cut_short_counts_as_a_failure() {
        // takes the connection, never answers the TLS handshake
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = silent.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut kept = vec![];
            loop {
                kept.push(silent.accept().await.unwrap());
            }
        });
        let health = Health::new();
        health.beat();
        let mut checks = checks(health, port).await;
        checks.upstream.tls_name = Some("localhost".into());
        checks.upstream.timeout = Duration::from_secs(10);
        for _ in 0..3 {
            // the prober gives up first (Kubernetes' 1 s default)
            let cut = tokio::time::timeout(
                Duration::from_millis(200),
                checks.answer("/healthz/upstream"),
            )
            .await;
            assert!(cut.is_err());
        }
        checks.upstream.every = Duration::from_secs(60);
        assert_eq!(
            checks.answer("/healthz/upstream").await.unwrap().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn the_upstream_check_names_the_certificate_as_the_proxy_does() {
        let config = crate::config::Config::from(|name| match name {
            "STILEBASE_UPSTREAM" => Some("https://origin.internal:8443".into()),
            "STILEBASE_UPSTREAM_HOST" => Some("www.shop.example".into()),
            _ => None,
        })
        .unwrap();
        let target = UpstreamTarget::of(&config);
        assert_eq!(
            (target.host.as_str(), target.port),
            ("origin.internal", 8443)
        );
        // the proxy's: STILEBASE_UPSTREAM_HOST, else STILEBASE_UPSTREAM_TLS_NAME over it, else the upstream's host
        assert_eq!(target.tls_name.as_deref(), Some("www.shop.example"));
        assert_eq!(target.tls_name, config.tls_name);
        let named = crate::config::Config::from(|name| match name {
            "STILEBASE_UPSTREAM" => Some("https://10.0.0.5".into()),
            "STILEBASE_UPSTREAM_TLS_NAME" => Some("origin.example.net".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            UpstreamTarget::of(&named).tls_name.as_deref(),
            Some("origin.example.net")
        );
        let bare = crate::config::Config::from(|name| match name {
            "STILEBASE_UPSTREAM" => Some("https://origin.internal".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            UpstreamTarget::of(&bare).tls_name.as_deref(),
            Some("origin.internal")
        );
    }

    #[test]
    fn health_connections_count_by_client() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        assert_eq!(client_of(a), client_of(b), "one /64, one client");
        assert_ne!(client_of(a), client_of("2001:db8:1:3::1".parse().unwrap()));
        assert_eq!(
            client_of("::ffff:10.0.0.1".parse().unwrap()),
            "10.0.0.1".parse::<IpAddr>().unwrap()
        );
        assert!(!is_public("10.1.2.3".parse().unwrap()) && !is_public("fd00::1".parse().unwrap()));
        assert!(is_public("203.0.113.1".parse().unwrap()) && is_public(a));
        let open = Arc::new(tokio::sync::Semaphore::new(CHECKS_AT_ONCE));
        let counts = Arc::new(std::sync::Mutex::new(Counts::default()));
        // public clients fill their share; private addresses still get in
        let mut held = vec![];
        for n in 0..CHECKS_AT_ONCE {
            let from = IpAddr::V4(std::net::Ipv4Addr::from(0xcb00_7100u32 + n as u32));
            if let Some(place) = Admitted::new(&open, &counts, from) {
                held.push(place);
            }
        }
        assert_eq!(held.len(), CHECKS_PUBLIC);
        assert!(Admitted::new(&open, &counts, "10.0.0.7".parse().unwrap()).is_some());
        drop(held);
        assert_eq!(counts.lock().unwrap().public, 0);
    }

    #[test]
    fn a_process_frozen_whole_isnt_a_stalled_loop() {
        let tick = Duration::from_millis(250);
        let start = Instant::now();
        let mut watch = Watch::new(tick, start);
        let limit = Duration::from_secs(10);
        // frozen 30 s: on waking, the heartbeat is 30 s old, but the watchdog saw none of it
        assert!(!watch.observe(
            start + Duration::from_secs(30),
            Duration::from_secs(30),
            0,
            limit
        ));
        // the loop beats again at once
        assert!(!watch.observe(
            start + Duration::from_millis(30_250),
            Duration::ZERO,
            0,
            limit
        ));
        // a loop that really stalls is still caught, after the watchdog has seen it stalled
        let mut at = start + Duration::from_millis(30_250);
        let mut age = Duration::ZERO;
        let mut fired = false;
        for _ in 0..60 {
            at += tick;
            age += tick;
            fired = watch.observe(at, age, 0, limit);
            if fired {
                break;
            }
        }
        assert!(
            fired && age >= Duration::from_millis(9_750) && age <= Duration::from_millis(10_250),
            "{age:?}"
        );
    }

    #[test]
    fn a_busy_loop_still_answering_isnt_stalled() {
        let tick = Duration::from_millis(250);
        let start = Instant::now();
        let mut watch = Watch::new(tick, start);
        let limit = Duration::from_secs(10);
        let (mut at, mut age, mut progress) = (start, Duration::ZERO, 0);
        // the heartbeat 30 s late, queued behind a flood, but answers keep finishing
        for _ in 0..120 {
            at += tick;
            age += tick;
            progress += 3;
            assert!(!watch.observe(at, age, progress, limit), "{age:?}");
        }
        // then nothing moves either: stalled, caught after `limit`
        let stalled_from = age;
        let mut fired = false;
        for _ in 0..60 {
            at += tick;
            age += tick;
            fired = watch.observe(at, age, progress, limit);
            if fired {
                break;
            }
        }
        let stalled = age - stalled_from;
        assert!(
            fired && stalled >= limit - MISSED && stalled <= limit,
            "{stalled:?}"
        );
    }

    #[test]
    fn the_watchdog_calls_out_a_stalled_heartbeat() {
        let health = Health::new();
        health.beat();
        let started = Instant::now();
        let (tell, told) = std::sync::mpsc::channel();
        watchdog(health.clone(), Duration::from_millis(600), move || {
            tell.send(()).unwrap()
        });
        told.recv().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(600));
    }

    #[test]
    fn the_heartbeat_file_is_rewritten_in_place_and_opened_again_when_replaced() {
        let path = std::env::temp_dir().join(format!("stilebase-gate-beat-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut open = None;
        write_heartbeat(&mut open, &path, b"1000000\n").unwrap();
        write_heartbeat(&mut open, &path, b"7\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"7\n");
        // deleted (a cleanup, a new tmpfs): written to the path again, not to the file no one reads
        std::fs::remove_file(&path).unwrap();
        write_heartbeat(&mut open, &path, b"8\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"8\n");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_self_check_failing_while_out_of_files_says_full_not_broken() {
        // nothing listens here: the self-check fails
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let health = Health::new();
        assert!(!self_check(address, &health).await);
        health.out_of_files();
        assert!(health.full());
        assert!(self_check(address, &health).await);
    }

    #[test]
    fn the_self_check_token_is_this_processs() {
        let health = Health::new();
        assert!(health.is_self_check(health.token.as_bytes()));
        assert!(!health.is_self_check(b"guess"));
        assert_ne!(health.token, Health::new().token);
    }

    #[test]
    fn sd_notify_writes_to_the_socket() {
        let path =
            std::env::temp_dir().join(format!("stilebase-gate-notify-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let socket = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        // only this test sets NOTIFY_SOCKET
        std::env::set_var("NOTIFY_SOCKET", &path);
        sd_notify("READY=1");
        std::env::remove_var("NOTIFY_SOCKET");
        let mut got = [0u8; 16];
        let read = socket.recv(&mut got).unwrap();
        assert_eq!(&got[..read], b"READY=1");
        let _ = std::fs::remove_file(&path);
    }
}
