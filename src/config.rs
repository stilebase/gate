//! The gate's configuration, from environment variables (README.md, "Configuration").

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use http::Uri;

use crate::address::{parse_networks, Network};
use crate::install::{bare_domain, parse_domains, parse_key, Key};

pub const DEFAULT_API_URL: &str = "https://stilebase.com";

#[derive(Clone, Debug)]
pub struct Config {
    /// The key (a site key or an install key) from `STILEBASE_KEY`; None: from `key_source`, or every request passes.
    pub key: Option<Key>,
    /// `STILEBASE_KEY_FILE` or `STILEBASE_KEY_SECRET_ARN`: the key read from it, again and again (`keys.rs`).
    pub key_source: Option<KeySource>,
    /// Why there's no key, for the warning at start.
    pub key_problem: Option<&'static str>,
    /// With an install key: `STILEBASE_DOMAIN`, when it's a bare domain.
    pub domain: Option<String>,
    /// `STILEBASE_DOMAIN` was set to something that isn't a bare domain (ignored, with a warning).
    pub domain_ignored: bool,
    /// With an install key: `STILEBASE_DOMAINS` (set at all, even to nothing usable: several sites), its domains and
    /// how many entries were ignored.
    pub domains: Option<(Vec<String>, usize)>,
    pub api_url: String,
    pub disabled: bool,
    /// Where the site is: a scheme and an authority (`http://app:3000`, `https://origin.example.com`).
    pub upstream: Uri,
    /// The `Host` sent to the site; None: the visitor's.
    pub upstream_host: Option<String>,
    /// With an `https` upstream, the name sent in TLS and checked against the site's certificate:
    /// `STILEBASE_UPSTREAM_TLS_NAME`, else `STILEBASE_UPSTREAM_HOST`; None: the upstream's own host.
    pub tls_name: Option<String>,
    /// `STILEBASE_UPSTREAM_HEADERS` (or `_FILE`): headers added to every request to the site.
    pub upstream_headers: UpstreamHeaders,
    pub listen: SocketAddr,
    pub connect_timeout: Duration,
    pub upstream_timeout: Duration,
    pub assume_https: bool,
    /// The owner's own proxies: only from them is `ip_header` read for the visitor's address.
    pub trusted_proxies: Vec<Network>,
    /// Entries of `STILEBASE_TRUSTED_PROXIES` left out (not an address, or a range too wide), for the warning at start.
    pub ignored_proxies: Vec<String>,
    pub ip_header: String,
    /// The most time a request carrying a payment takes in all, from its arrival.
    pub paid_budget: Duration,
    /// The most bytes of paid answers held at once.
    pub hold_budget_bytes: u64,
    /// `STILEBASE_OPEN_FILES`: the open-files limit the owner chose; None: sized to the memory (`limits.rs`).
    pub open_files: Option<u64>,
    /// `STILEBASE_ORIGIN_SECRETS`: a connection carrying one in `X-Stilebase-Origin` is a trusted peer.
    pub origin_secrets: OriginSecrets,
    /// Where the health checks are served.
    /// Where the health checks listen; `None`: switched off (`STILEBASE_HEALTH_PORT=off`).
    pub health_listen: Option<SocketAddr>,
    /// Whether the watchdog ends a process whose loop stalled (`STILEBASE_WATCHDOG_EXIT`); otherwise it's only
    /// reported (`/healthz/live`, systemd's watchdog).
    pub watchdog_exit: bool,
    /// A file the event loop touches each heartbeat, for a timer outside the process.
    pub heartbeat_file: Option<PathBuf>,
    /// On SIGTERM, how long idle connections are left for the client to close; zero: a single gate (no idle wait, its
    /// checks stay `200`).
    pub drain_idle: Duration,
    /// A client connection idle this long is closed.
    pub idle_timeout: Duration,
    /// A failure made to happen, for tests only: never set from the environment.
    #[doc(hidden)]
    pub fault: Option<Fault>,
}

/// Where a test makes the gate fail (`Config::fault`).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Reading the request, before anything is decided.
    Reading,
    /// In the request's flow, before it's decided (outside the decision itself).
    Flow,
    /// Deciding.
    Deciding,
    /// Between `pass` and sending the request on.
    AfterPass,
    /// Settling a held answer, after the site got the request.
    Settling,
}

/// Headers added to every request to the site: their values never printed (`Debug` names only the headers).
#[derive(Clone, Default)]
pub struct UpstreamHeaders(pub Vec<(http::HeaderName, http::HeaderValue)>);

impl std::fmt::Debug for UpstreamHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.0.iter().map(|(n, _)| n.as_str()).collect();
        write!(f, "UpstreamHeaders({names:?}, values hidden)")
    }
}

/// Headers the gate sets itself or never sends on: not settable by `STILEBASE_UPSTREAM_HEADERS`.
fn reserved_header(name: &str) -> bool {
    let name = name.replace('_', "-");
    const RESERVED: [&str; 14] = [
        "host",
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "content-length",
        "payment-signature",
        "x-payment",
        "x-stilebase-origin",
    ];
    RESERVED.contains(&name.as_str())
        || name.starts_with("x-forwarded-")
        || name.starts_with("stilebase-")
}

/// A `Host` value's host: its port dropped, an IPv6 address out of its brackets, in lower case.
fn host_of(value: &str) -> String {
    let host = match value.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => value
            .rsplit_once(':')
            .filter(|(_, port)| port.parse::<u16>().is_ok())
            .map_or(value, |(name, _)| name),
    };
    host.to_ascii_lowercase()
}

/// `Name: value` lines (blank lines and lines starting with `#` skipped); `source` names the variable in errors,
/// which never carry a value.
fn parse_upstream_headers(text: &str, source: &str) -> Result<UpstreamHeaders, String> {
    let mut headers = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line_no = number + 1;
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!(
                "{source}, line {line_no}: not a header (Name: value)"
            ));
        };
        let name = name.trim().to_ascii_lowercase();
        let parsed = http::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("{source}, line {line_no}: not a header name"))?;
        if reserved_header(&name) {
            return Err(format!(
                "{source}, line {line_no}: {name} is the gate's own to set"
            ));
        }
        let value = http::HeaderValue::from_str(value.trim()).map_err(|_| {
            format!("{source}, line {line_no}: {name}'s value can't be sent as a header")
        })?;
        headers.push((parsed, value));
    }
    Ok(UpstreamHeaders(headers))
}

/// Where the key is read from while the gate runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeySource {
    /// `STILEBASE_KEY_FILE`.
    File(PathBuf),
    /// `STILEBASE_KEY_SECRET_ARN`: the secret's ARN and its region.
    Secret { arn: String, region: String },
}

/// A Secrets Manager secret's region, from its ARN (`arn:<partition>:secretsmanager:<region>:<account>:secret:<name>`).
fn secret_region(arn: &str) -> Option<String> {
    let parts: Vec<&str> = arn.splitn(7, ':').collect();
    let [prefix, partition, service, region, account, kind, name] = parts.as_slice() else {
        return None;
    };
    let region_ok = !region.is_empty()
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let ok = *prefix == "arn"
        && partition.starts_with("aws")
        && *service == "secretsmanager"
        && region_ok
        && account.len() == 12
        && account.bytes().all(|b| b.is_ascii_digit())
        && *kind == "secret"
        && !name.is_empty();
    ok.then(|| region.to_string())
}

/// The origin secrets: never printed (`Debug` says only how many).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct OriginSecrets(pub Vec<String>);

impl std::fmt::Debug for OriginSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OriginSecrets({} hidden)", self.0.len())
    }
}

/// The longest an origin secret may be, and the shortest.
const ORIGIN_SECRET_LENGTHS: std::ops::RangeInclusive<usize> = 32..=256;

/// A cgroup's memory limit in bytes, from its v2 `memory.max` or v1 `memory.limit_in_bytes`; None: no limit.
fn cgroup_limit(dir: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(dir.join("memory.max"))
        .or_else(|_| std::fs::read_to_string(dir.join("memory.limit_in_bytes")))
        .ok()?;
    // "max", or v1's "no limit" written as a number near 2^63
    text.trim()
        .parse::<u64>()
        .ok()
        .filter(|bytes| *bytes < (1 << 62))
}

/// The process's memory limit: the smallest set on its own cgroup or any above it (`self_cgroup` is
/// `/proc/self/cgroup`, `root` the cgroup mount).
fn memory_limit(root: &Path, self_cgroup: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(self_cgroup).unwrap_or_default();
    let mut limits = Vec::new();
    for line in text.lines() {
        // v2: "0::/system.slice/gate.service"; v1: "4:memory:/docker/abc"
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let base = match controllers {
            "" => root.to_path_buf(),
            c if c.split(',').any(|c| c == "memory") => root.join("memory"),
            _ => continue,
        };
        let mut dir = base.join(path.trim_start_matches('/'));
        loop {
            limits.extend(cgroup_limit(&dir));
            if dir == base || !dir.pop() || !dir.starts_with(&base) {
                break;
            }
        }
    }
    // inside a container the process's own cgroup is the mount's root
    limits.extend(cgroup_limit(root));
    limits.extend(cgroup_limit(&root.join("memory")));
    limits.into_iter().min()
}

/// The process's memory as the system says it: its cgroup limit (its own or any above it) and the host's
/// (`meminfo`), each None where it can't be read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Memory {
    pub limit: Option<u64>,
    pub host: Option<u64>,
}

impl Memory {
    /// What the process may use: its limit, never more than the host has; the host's where there's no limit.
    pub fn usable(self) -> Option<u64> {
        match (self.limit, self.host) {
            (Some(limit), Some(host)) => Some(limit.min(host)),
            (limit, host) => limit.or(host),
        }
    }
}

/// The process's memory ([`Memory`]) from the cgroup mount (`root`), `/proc/self/cgroup` and `/proc/meminfo`.
pub fn memory(root: &Path, self_cgroup: &Path, meminfo: &Path) -> Memory {
    let host = || {
        let text = std::fs::read_to_string(meminfo).ok()?;
        let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib * 1024)
    };
    Memory {
        limit: memory_limit(root, self_cgroup),
        host: host(),
    }
}

/// The memory of the process running here ([`memory`] on the system's own paths).
pub fn own_memory() -> Memory {
    memory(
        Path::new("/sys/fs/cgroup"),
        Path::new("/proc/self/cgroup"),
        Path::new("/proc/meminfo"),
    )
}

/// A quarter of the memory ([`Memory::usable`]); 64 MiB where it can't be read.
pub fn default_hold_budget(root: &Path, self_cgroup: &Path, meminfo: &Path) -> u64 {
    memory(root, self_cgroup, meminfo)
        .usable()
        .map_or(64 * 1024 * 1024, |bytes| (bytes / 4).max(1024 * 1024))
}

fn seconds(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: u64,
    zero_allowed: bool,
) -> Result<Duration, String> {
    match get(name).filter(|v| !v.trim().is_empty()) {
        None => Ok(Duration::from_secs(default)),
        Some(v) => match v.trim().parse::<u64>() {
            Ok(s) if (s > 0 || zero_allowed) && s <= 86_400 => Ok(Duration::from_secs(s)),
            _ => Err(format!("{name} must be a number of seconds")),
        },
    }
}

/// `http(s)://host[:port]`, nothing after: the upstream's and the API's form.
fn origin(text: &str) -> Option<Uri> {
    let uri: Uri = text.trim().parse().ok()?;
    let scheme_ok = matches!(uri.scheme_str(), Some("http" | "https"));
    let path_ok = uri.path_and_query().is_none_or(|p| p.as_str() == "/");
    (scheme_ok && uri.authority().is_some() && path_ok).then_some(uri)
}

fn switched_on(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

fn millis(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: u64,
) -> Result<Duration, String> {
    match get(name).filter(|v| !v.trim().is_empty()) {
        None => Ok(Duration::from_millis(default)),
        Some(v) => match v.trim().parse::<u64>() {
            Ok(ms) if ms > 0 => Ok(Duration::from_millis(ms)),
            _ => Err(format!("{name} must be a positive number of milliseconds")),
        },
    }
}

impl Config {
    /// The configuration from `get` (the environment, or a test's values). An error: the gate can't start.
    pub fn from(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let set = |name: &str| {
            get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let raw_key = set("STILEBASE_KEY");
        let key_file = set("STILEBASE_KEY_FILE");
        let secret_arn = set("STILEBASE_KEY_SECRET_ARN");
        let sources = [raw_key.is_some(), key_file.is_some(), secret_arn.is_some()];
        if sources.iter().filter(|s| **s).count() > 1 {
            return Err("set one of STILEBASE_KEY, STILEBASE_KEY_FILE and STILEBASE_KEY_SECRET_ARN, not several".into());
        }
        let key = raw_key.as_deref().and_then(parse_key);
        let key_source = match (key_file, secret_arn) {
            (Some(path), _) => Some(KeySource::File(PathBuf::from(path))),
            (_, Some(arn)) => {
                let region = secret_region(&arn).ok_or(
                    "STILEBASE_KEY_SECRET_ARN must be a Secrets Manager secret's ARN (arn:aws:secretsmanager:<region>:<account>:secret:<name>)",
                )?;
                Some(KeySource::Secret { arn, region })
            }
            _ => None,
        };
        let key_problem = match (&key, &raw_key, &key_source) {
            (Some(_), _, _) | (None, None, Some(_)) => None,
            (None, None, None) => Some(
                "None of STILEBASE_KEY, STILEBASE_KEY_FILE and STILEBASE_KEY_SECRET_ARN is set: every request passes",
            ),
            (None, Some(_), _) => Some(
                "STILEBASE_KEY isn't a site key (sbk_…) or an install key (sbi_…): every request passes",
            ),
        };
        let domain_text = set("STILEBASE_DOMAIN");
        let domain = domain_text.as_deref().and_then(bare_domain);
        let domains = get("STILEBASE_DOMAINS").and_then(|value| {
            let (listed, ignored) = parse_domains([value.as_str()]);
            // set at all (even to nothing usable): several sites, never the key's primary
            (!listed.is_empty() || ignored > 0).then(|| {
                // STILEBASE_DOMAIN first; it can push the 50th out
                let firsts: Vec<&str> = domain.iter().map(String::as_str).collect();
                let all: Vec<&str> = firsts
                    .into_iter()
                    .chain(listed.iter().map(String::as_str))
                    .collect();
                let (combined, pushed) = parse_domains(all);
                (combined, ignored + pushed)
            })
        });
        let origin_secrets: Vec<String> = get("STILEBASE_ORIGIN_SECRETS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if origin_secrets.len() > 2
            || origin_secrets.iter().any(|s| {
                !ORIGIN_SECRET_LENGTHS.contains(&s.len()) || http::HeaderValue::from_str(s).is_err()
            })
        {
            return Err("STILEBASE_ORIGIN_SECRETS must be one or two values (current, next), each 32 to 256 visible ASCII characters, separated by a comma".into());
        }
        let health_port = match get("STILEBASE_HEALTH_PORT").filter(|v| !v.trim().is_empty()) {
            None => Some(8081),
            Some(v) if v.trim().eq_ignore_ascii_case("off") => None,
            Some(v) => Some(
                v.trim()
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or("STILEBASE_HEALTH_PORT must be a port number, or off")?,
            ),
        };
        let api_text = get("STILEBASE_API_URL").unwrap_or_default();
        let api_url = if api_text.trim().is_empty() {
            DEFAULT_API_URL.to_string()
        } else {
            origin(&api_text)
                .ok_or("STILEBASE_API_URL must be a URL like https://stilebase.com (a scheme and a host, no path)")?;
            api_text.trim().trim_end_matches('/').to_string()
        };
        let upstream = origin(&get("STILEBASE_UPSTREAM").unwrap_or_default()).ok_or(
            "STILEBASE_UPSTREAM must be a URL like http://app:3000 (a scheme and a host, no path)",
        )?;
        let upstream_host = get("STILEBASE_UPSTREAM_HOST")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        if upstream_host
            .as_deref()
            .is_some_and(|h| http::HeaderValue::from_str(h).is_err() || !h.is_ascii())
        {
            return Err(
                "STILEBASE_UPSTREAM_HOST must be a host name in ASCII (punycode for others)".into(),
            );
        }
        let https = upstream.scheme_str() == Some("https");
        let tls_name = match get("STILEBASE_UPSTREAM_TLS_NAME")
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
        {
            Some(_) if !https => {
                return Err(
                    "STILEBASE_UPSTREAM_TLS_NAME is only for an https STILEBASE_UPSTREAM".into(),
                )
            }
            Some(name) => Some(name),
            None if https => upstream_host.as_deref().map(host_of),
            None => None,
        };
        if let Some(name) = &tls_name {
            if rustls::pki_types::ServerName::try_from(name.clone()).is_err() {
                return Err(
                    "STILEBASE_UPSTREAM_TLS_NAME (or STILEBASE_UPSTREAM_HOST) must be a host name or an address".into(),
                );
            }
        }
        let upstream_headers =
            match (
                get("STILEBASE_UPSTREAM_HEADERS").filter(|v| !v.trim().is_empty()),
                get("STILEBASE_UPSTREAM_HEADERS_FILE")
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty()),
            ) {
                (Some(_), Some(_)) => return Err(
                    "set STILEBASE_UPSTREAM_HEADERS or STILEBASE_UPSTREAM_HEADERS_FILE, not both"
                        .into(),
                ),
                (Some(text), None) => parse_upstream_headers(&text, "STILEBASE_UPSTREAM_HEADERS")?,
                (None, Some(file)) => {
                    let text = std::fs::read_to_string(&file)
                        .map_err(|_| "STILEBASE_UPSTREAM_HEADERS_FILE can't be read".to_string())?;
                    parse_upstream_headers(&text, "STILEBASE_UPSTREAM_HEADERS_FILE")?
                }
                (None, None) => UpstreamHeaders::default(),
            };
        let proxies_text = get("STILEBASE_TRUSTED_PROXIES").unwrap_or_default();
        let entries: Vec<&str> = proxies_text
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|e| !e.is_empty())
            .collect();
        let mut ignored_proxies = Vec::new();
        let trusted_proxies = parse_networks(&entries, &mut ignored_proxies);
        let ip_header = get("STILEBASE_IP_HEADER")
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "x-forwarded-for".into());
        if http::HeaderName::from_bytes(ip_header.as_bytes()).is_err() {
            return Err("STILEBASE_IP_HEADER must be a header name".into());
        }
        if ip_header.starts_with("cloudfront-") && origin_secrets.is_empty() {
            return Err(format!("STILEBASE_IP_HEADER={ip_header} is read only on requests carrying the origin secret: set STILEBASE_ORIGIN_SECRETS (and the CDN's X-Stilebase-Origin header)"));
        }
        let hold_budget_bytes =
            match get("STILEBASE_HOLD_BUDGET_BYTES").filter(|v| !v.trim().is_empty()) {
                None => default_hold_budget(
                    Path::new("/sys/fs/cgroup"),
                    Path::new("/proc/self/cgroup"),
                    Path::new("/proc/meminfo"),
                ),
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|b| *b > 0)
                    .ok_or("STILEBASE_HOLD_BUDGET_BYTES must be a positive number of bytes")?,
            };
        let open_files = match get("STILEBASE_OPEN_FILES").filter(|v| !v.trim().is_empty()) {
            None => None,
            Some(v) => Some(
                v.trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1024..=16_777_216).contains(n))
                    .ok_or(
                        "STILEBASE_OPEN_FILES must be a number of open files from 1024 to 16777216",
                    )?,
            ),
        };
        let listen: SocketAddr = get("STILEBASE_LISTEN")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "0.0.0.0:8080".into())
            .trim()
            .parse()
            .map_err(|_| {
                "STILEBASE_LISTEN must be an address and port, like 0.0.0.0:8080".to_string()
            })?;
        let health_ip = match get("STILEBASE_HEALTH_LISTEN").filter(|v| !v.trim().is_empty()) {
            None => listen.ip(),
            Some(v) => v.trim().parse::<std::net::IpAddr>().map_err(|_| {
                "STILEBASE_HEALTH_LISTEN must be an address, like 10.0.1.5 (the port is STILEBASE_HEALTH_PORT)".to_string()
            })?,
        };
        let health_listen = health_port.map(|port| SocketAddr::new(health_ip, port));
        if let Some(port) = health_port {
            if port == listen.port() {
                return Err(
                    "STILEBASE_HEALTH_PORT must differ from STILEBASE_LISTEN's port".into(),
                );
            }
            // a site on this host on the health port: the gate would take the site's port, or the site the gate's
            let local = upstream.host().is_some_and(|h| {
                h.eq_ignore_ascii_case("localhost")
                    || h.trim_start_matches('[')
                        .trim_end_matches(']')
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
            });
            let upstream_port =
                upstream
                    .port_u16()
                    .unwrap_or(if upstream.scheme_str() == Some("https") {
                        443
                    } else {
                        80
                    });
            if local && upstream_port == port {
                return Err(format!("STILEBASE_HEALTH_PORT is {port}, your site's port on this host: set another one (or off)"));
            }
        }
        Ok(Config {
            key,
            key_problem,
            domain_ignored: domain_text.is_some() && domain.is_none(),
            domain,
            domains,
            api_url,
            disabled: switched_on(get("STILEBASE_DISABLED").as_deref()),
            upstream,
            upstream_host,
            tls_name,
            upstream_headers,
            listen,
            connect_timeout: millis(&get, "STILEBASE_UPSTREAM_CONNECT_TIMEOUT_MS", 2_000)?,
            upstream_timeout: millis(&get, "STILEBASE_UPSTREAM_TIMEOUT_MS", 25_000)?,
            assume_https: !matches!(
                get("STILEBASE_ASSUME_HTTPS")
                    .map(|v| v.trim().to_ascii_lowercase())
                    .as_deref(),
                Some("0" | "false" | "no" | "off")
            ),
            trusted_proxies,
            ignored_proxies,
            ip_header,
            paid_budget: millis(&get, "STILEBASE_PAID_BUDGET_MS", 25_000)?,
            hold_budget_bytes,
            open_files,
            key_source,
            origin_secrets: OriginSecrets(origin_secrets),
            health_listen,
            watchdog_exit: switched_on(get("STILEBASE_WATCHDOG_EXIT").as_deref()),
            heartbeat_file: get("STILEBASE_HEARTBEAT_FILE")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            drain_idle: seconds(&get, "STILEBASE_DRAIN_IDLE_S", 0, true)?,
            idle_timeout: seconds(&get, "STILEBASE_IDLE_TIMEOUT_S", 150, false)?,
            fault: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn config(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let env: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from(|name| env.get(name).cloned())
    }

    #[test]
    fn the_upstream_is_required_and_has_no_path() {
        assert!(config(&[]).is_err());
        assert!(config(&[("STILEBASE_UPSTREAM", "ftp://app")]).is_err());
        assert!(config(&[("STILEBASE_UPSTREAM", "http://app:3000/base")]).is_err());
        let ok = config(&[("STILEBASE_UPSTREAM", "http://app:3000")]).unwrap();
        assert_eq!(ok.upstream.authority().unwrap().as_str(), "app:3000");
        assert_eq!(ok.api_url, DEFAULT_API_URL);
        assert!(ok.key.is_none() && ok.key_problem.is_some() && ok.assume_https && !ok.disabled);
    }

    #[test]
    fn the_open_files_setting_is_a_number_in_range_or_automatic() {
        let up = ("STILEBASE_UPSTREAM", "http://app:3000");
        assert_eq!(config(&[up]).unwrap().open_files, None);
        assert_eq!(
            config(&[up, ("STILEBASE_OPEN_FILES", " ")])
                .unwrap()
                .open_files,
            None
        );
        assert_eq!(
            config(&[up, ("STILEBASE_OPEN_FILES", "65536")])
                .unwrap()
                .open_files,
            Some(65_536)
        );
        for bad in ["100", "lots", "-1", "99999999"] {
            assert!(
                config(&[up, ("STILEBASE_OPEN_FILES", bad)]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_bad_api_url_or_upstream_host_never_starts() {
        let up = ("STILEBASE_UPSTREAM", "http://app:3000");
        assert!(config(&[up, ("STILEBASE_API_URL", "stilebase.com")]).is_err());
        assert!(config(&[up, ("STILEBASE_API_URL", "https://stilebase.com/v1")]).is_err());
        assert!(config(&[up, ("STILEBASE_UPSTREAM_HOST", "bücher.de")]).is_err());
        assert!(config(&[up, ("STILEBASE_UPSTREAM_HOST", "xn--bcher-kva.de")]).is_ok());
    }

    #[test]
    fn trusted_proxies_leave_out_what_isnt_one() {
        let c = config(&[
            ("STILEBASE_UPSTREAM", "http://app:3000"),
            (
                "STILEBASE_TRUSTED_PROXIES",
                "10.0.0.0/8, 0.0.0.0/0 nonsense fd00::/8",
            ),
        ])
        .unwrap();
        assert_eq!(c.trusted_proxies.len(), 2);
        assert_eq!(c.ignored_proxies.len(), 2);
        assert_eq!(c.ip_header, "x-forwarded-for");
    }

    #[test]
    fn the_hold_budget_is_a_quarter_of_the_memory() {
        let dir = std::env::temp_dir().join(format!("stilebase-gate-mem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("cgroup");
        std::fs::create_dir_all(root.join("system.slice/gate.service")).unwrap();
        std::fs::create_dir_all(root.join("memory/docker/abc")).unwrap();
        let meminfo = dir.join("meminfo");
        let own = dir.join("self");
        std::fs::write(&meminfo, "MemTotal:        8000000 kB\nMemFree: 1 kB\n").unwrap();
        let host = 8_000_000 * 1024 / 4;
        let budget = || default_hold_budget(&root, &own, &meminfo);
        assert_eq!(budget(), host, "the host's, without cgroups");
        std::fs::write(&own, "0::/system.slice/gate.service\n").unwrap();
        std::fs::write(root.join("memory.max"), "max\n").unwrap();
        assert_eq!(budget(), host, "v2 without a limit");
        std::fs::write(
            root.join("system.slice/gate.service/memory.max"),
            "536870912\n",
        )
        .unwrap();
        assert_eq!(budget(), 128 * 1024 * 1024, "a systemd unit's MemoryMax");
        std::fs::write(root.join("system.slice/memory.max"), "268435456\n").unwrap();
        assert_eq!(budget(), 64 * 1024 * 1024, "the smallest up the tree");
        std::fs::write(&own, "4:cpu,memory:/docker/abc\n").unwrap();
        std::fs::write(
            root.join("memory/docker/abc/memory.limit_in_bytes"),
            "9223372036854771712\n",
        )
        .unwrap();
        std::fs::write(root.join("memory.max"), "1073741824\n").unwrap();
        assert_eq!(
            budget(),
            256 * 1024 * 1024,
            "v1 without a limit, the mount's root with one (a container's)"
        );
        assert_eq!(
            default_hold_budget(&dir.join("x"), &dir.join("x"), &dir.join("x")),
            64 * 1024 * 1024
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn origin_secrets_never_print() {
        let secret = "q".repeat(40);
        let c = config(&[
            ("STILEBASE_UPSTREAM", "http://app:3000"),
            ("STILEBASE_ORIGIN_SECRETS", &secret),
        ])
        .unwrap();
        assert!(!format!("{c:?}").contains(&secret));
    }

    #[test]
    fn origin_secrets_are_long_and_at_most_two() {
        let up = ("STILEBASE_UPSTREAM", "http://app:3000");
        let a = "a".repeat(32);
        let b = "b".repeat(40);
        let both = format!("{a}, {b}");
        assert_eq!(
            config(&[up, ("STILEBASE_ORIGIN_SECRETS", &both)])
                .unwrap()
                .origin_secrets,
            OriginSecrets(vec![a.clone(), b])
        );
        assert!(config(&[up, ("STILEBASE_ORIGIN_SECRETS", "short")]).is_err());
        assert!(config(&[up, ("STILEBASE_ORIGIN_SECRETS", &format!("{a},{a},{a}"))]).is_err());
    }

    #[test]
    fn the_key_from_one_place() {
        let up = ("STILEBASE_UPSTREAM", "http://app:3000");
        let c = config(&[up, ("STILEBASE_KEY_FILE", "/run/secrets/key")]).unwrap();
        assert!(c.key.is_none() && c.key_problem.is_none());
        assert_eq!(
            c.key_source,
            Some(KeySource::File(PathBuf::from("/run/secrets/key")))
        );
        let both = config(&[
            up,
            ("STILEBASE_KEY_FILE", "/k"),
            ("STILEBASE_KEY", "nonsense"),
        ]);
        assert!(both.is_err(), "one place only");
        let arn = "arn:aws:secretsmanager:eu-central-1:123456789012:secret:stilebase/key-AbC123";
        let c = config(&[up, ("STILEBASE_KEY_SECRET_ARN", arn)]).unwrap();
        assert_eq!(
            c.key_source,
            Some(KeySource::Secret {
                arn: arn.into(),
                region: "eu-central-1".into()
            })
        );
        assert!(
            config(&[up, ("STILEBASE_KEY_SECRET_ARN", "stilebase/key")]).is_err(),
            "an ARN"
        );
        let install = format!(
            "sbi_{}_{}",
            "6f1c2b3a4d5e4f608a7b9c0d1e2f3a4b",
            "b".repeat(64)
        );
        let c = config(&[
            up,
            ("STILEBASE_KEY", &install),
            ("STILEBASE_DOMAIN", " Shop.Example.com "),
        ])
        .unwrap();
        assert!(matches!(c.key, Some(Key::Install(_))));
        assert_eq!(c.domain.as_deref(), Some("shop.example.com"));
        assert!(c.domains.is_none());
        let c = config(&[
            up,
            ("STILEBASE_DOMAIN", "https://x.com"),
            ("STILEBASE_DOMAINS", "a.com, b.com,bad/"),
        ])
        .unwrap();
        assert!(c.domain.is_none() && c.domain_ignored);
        assert_eq!(
            c.domains,
            Some((vec!["a.com".to_string(), "b.com".to_string()], 1))
        );
        let c = config(&[
            up,
            ("STILEBASE_DOMAIN", "z.com"),
            ("STILEBASE_DOMAINS", "a.com,z.com"),
        ])
        .unwrap();
        assert_eq!(
            c.domains.unwrap().0,
            ["z.com", "a.com"],
            "STILEBASE_DOMAIN first, once"
        );
        assert_eq!(
            config(&[up, ("STILEBASE_DOMAINS", ",, ")]).unwrap().domains,
            None,
            "nothing at all"
        );
        assert_eq!(
            config(&[up, ("STILEBASE_DOMAINS", "bad")]).unwrap().domains,
            Some((vec![], 1))
        );
        let c = config(&[
            up,
            ("STILEBASE_HEALTH_PORT", "9000"),
            ("STILEBASE_DRAIN_IDLE_S", "0"),
        ])
        .unwrap();
        assert_eq!(c.health_listen.unwrap().port(), 9000);
        assert_eq!(c.drain_idle, Duration::ZERO);
    }

    #[test]
    fn a_site_key_and_switches() {
        let key = format!(
            "sbk_{}_{}",
            "8f14e45fceea467a95751e2a5e4c8a01",
            "a".repeat(64)
        );
        let c = config(&[
            ("STILEBASE_UPSTREAM", "https://origin.example.com"),
            ("STILEBASE_KEY", &key),
            ("STILEBASE_API_URL", "http://127.0.0.1:9/"),
            ("STILEBASE_DISABLED", "yes"),
            ("STILEBASE_ASSUME_HTTPS", "off"),
        ])
        .unwrap();
        assert_eq!(
            match c.key.unwrap() {
                Key::Site(site) => site.gateway_id,
                Key::Install(_) => unreachable!(),
            },
            "8f14e45f-ceea-467a-9575-1e2a5e4c8a01"
        );
        assert_eq!(c.api_url, "http://127.0.0.1:9");
        assert!(c.disabled && !c.assume_https);
        assert!(
            !format!("{:?}", parse_key(&key)).contains(&"a".repeat(64)),
            "the secret never reaches a log"
        );
    }

    #[test]
    fn the_upstreams_tls_name() {
        let tls = ("STILEBASE_UPSTREAM", "https://10.0.0.5");
        assert_eq!(config(&[tls]).unwrap().tls_name, None);
        let host = ("STILEBASE_UPSTREAM_HOST", "Shop.Example.com:8443");
        assert_eq!(
            config(&[tls, host]).unwrap().tls_name.as_deref(),
            Some("shop.example.com")
        );
        let name = ("STILEBASE_UPSTREAM_TLS_NAME", "origin.example.com");
        assert_eq!(
            config(&[tls, host, name]).unwrap().tls_name.as_deref(),
            Some("origin.example.com")
        );
        // only for https; and a name it can be
        assert!(config(&[("STILEBASE_UPSTREAM", "http://app:3000"), name]).is_err());
        assert!(config(&[tls, ("STILEBASE_UPSTREAM_TLS_NAME", "not a name")]).is_err());
        // an IPv6 address, bracketed in Host
        for v6 in ["[2001:db8::1]", "[2001:db8::1]:8443"] {
            let set = config(&[
                ("STILEBASE_UPSTREAM", "https://[2001:db8::1]"),
                ("STILEBASE_UPSTREAM_HOST", v6),
            ]);
            assert_eq!(
                set.unwrap().tls_name.as_deref(),
                Some("2001:db8::1"),
                "{v6}"
            );
        }
        // an http upstream sends no TLS name, whatever its Host
        assert_eq!(
            config(&[("STILEBASE_UPSTREAM", "http://app:3000"), host])
                .unwrap()
                .tls_name,
            None
        );
    }

    #[test]
    fn headers_added_upstream() {
        let up = ("STILEBASE_UPSTREAM", "http://app:3000");
        let set = config(&[
            up,
            (
                "STILEBASE_UPSTREAM_HEADERS",
                "X-Origin-Secret: s3cret value\n# a note\n\nX-Env:prod",
            ),
        ])
        .unwrap();
        let names: Vec<(&str, &str)> = set
            .upstream_headers
            .0
            .iter()
            .map(|(n, v)| (n.as_str(), v.to_str().unwrap()))
            .collect();
        assert_eq!(
            names,
            [("x-origin-secret", "s3cret value"), ("x-env", "prod")]
        );
        assert!(!format!("{:?}", set.upstream_headers).contains("s3cret"));
        for reserved in [
            "Host: a",
            "X-Forwarded-For: 1.2.3.4",
            "x_payment: x",
            "Connection: close",
            "Stilebase-Signature: x",
            "X-Stilebase-Origin: x",
        ] {
            let error = config(&[up, ("STILEBASE_UPSTREAM_HEADERS", reserved)]).unwrap_err();
            assert!(error.contains("the gate's own"), "{reserved}: {error}");
        }
        let error = config(&[
            up,
            (
                "STILEBASE_UPSTREAM_HEADERS",
                "X-Origin-Secret: bad\u{7f}value",
            ),
        ])
        .unwrap_err();
        assert!(!error.contains("bad"), "{error}");
        assert!(config(&[up, ("STILEBASE_UPSTREAM_HEADERS", "no colon")]).is_err());
        let file = std::env::temp_dir().join(format!("stilebase-headers-{}", std::process::id()));
        std::fs::write(&file, "X-Origin-Secret: from a file\n").unwrap();
        let path = file.display().to_string();
        let from_file = config(&[up, ("STILEBASE_UPSTREAM_HEADERS_FILE", &path)]).unwrap();
        assert_eq!(from_file.upstream_headers.0.len(), 1);
        assert!(config(&[
            up,
            ("STILEBASE_UPSTREAM_HEADERS_FILE", &path),
            ("STILEBASE_UPSTREAM_HEADERS", "X-A: b")
        ])
        .is_err());
        std::fs::remove_file(file).unwrap();
    }
}
