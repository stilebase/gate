//! The gate's configuration, from environment variables (README.md, "Configuration").

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use http::Uri;

use crate::address::{parse_networks, Network};
use crate::signing::{parse_site_key, SiteKey};

pub const DEFAULT_API_URL: &str = "https://stilebase.com";

#[derive(Clone, Debug)]
pub struct Config {
    /// The site key from `STILEBASE_KEY`; None: from `key_file`, or every request passes.
    pub key: Option<SiteKey>,
    /// `STILEBASE_KEY_FILE`: the key read from it, again and again (`keys.rs`), when `STILEBASE_KEY` is unset.
    pub key_file: Option<PathBuf>,
    /// Why there's no key, for the warning at start.
    pub key_problem: Option<&'static str>,
    pub api_url: String,
    pub disabled: bool,
    /// Where the site is: a scheme and an authority (`http://app:3000`, `https://origin.example.com`).
    pub upstream: Uri,
    /// The `Host` sent to the site; None: the visitor's.
    pub upstream_host: Option<String>,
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
    /// `STILEBASE_ORIGIN_SECRETS`: a connection carrying one in `X-Stilebase-Origin` is a trusted peer.
    pub origin_secrets: Vec<String>,
    /// Where the health checks are served.
    pub health_listen: SocketAddr,
    /// A file the event loop touches each heartbeat, for a timer outside the process.
    pub heartbeat_file: Option<PathBuf>,
    /// On SIGTERM, how long idle connections are left for the client to close; zero: a single gate (no idle wait, its
    /// checks stay `200`).
    pub drain_idle: Duration,
    /// A client connection idle this long is closed.
    pub idle_timeout: Duration,
}

/// The longest an origin secret may be, and the shortest.
const ORIGIN_SECRET_LENGTHS: std::ops::RangeInclusive<usize> = 32..=256;

/// A quarter of the memory: the cgroup's limit under `root` (v2 `memory.max`, v1 `memory/memory.limit_in_bytes`) when
/// there is one, else the host's (`/proc/meminfo`); 64 MiB where neither can be read.
pub fn default_hold_budget(root: &Path, meminfo: &Path) -> u64 {
    let read = |path: PathBuf| std::fs::read_to_string(path).ok();
    let limit = read(root.join("memory.max"))
        .or_else(|| read(root.join("memory/memory.limit_in_bytes")))
        .and_then(|text| text.trim().parse::<u64>().ok())
        // v1 writes "no limit" as a number near 2^63
        .filter(|bytes| *bytes < (1 << 62));
    let host = || {
        let text = std::fs::read_to_string(meminfo).ok()?;
        let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib * 1024)
    };
    limit
        .or_else(host)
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
        let raw_key = get("STILEBASE_KEY").unwrap_or_default();
        let key = parse_site_key(&raw_key);
        let key_file = get("STILEBASE_KEY_FILE")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let key_problem = match (&key, raw_key.trim().is_empty(), &key_file) {
            (Some(_), _, Some(_)) => {
                Some("STILEBASE_KEY and STILEBASE_KEY_FILE are both set: STILEBASE_KEY is used")
            }
            (Some(_), _, None) => None,
            (None, true, Some(_)) => None,
            (None, true, None) => {
                Some("Neither STILEBASE_KEY nor STILEBASE_KEY_FILE is set: every request passes")
            }
            (None, false, _) => {
                Some("STILEBASE_KEY isn't a site key (sbk_…): every request passes")
            }
        };
        // a bad STILEBASE_KEY is still the key the owner chose: the file isn't read instead
        let key_file = key_file.filter(|_| raw_key.trim().is_empty());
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
            None => 8081,
            Some(v) => v
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or("STILEBASE_HEALTH_PORT must be a port number")?,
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
        let hold_budget_bytes = match get("STILEBASE_HOLD_BUDGET_BYTES")
            .filter(|v| !v.trim().is_empty())
        {
            None => default_hold_budget(Path::new("/sys/fs/cgroup"), Path::new("/proc/meminfo")),
            Some(v) => v
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|b| *b > 0)
                .ok_or("STILEBASE_HOLD_BUDGET_BYTES must be a positive number of bytes")?,
        };
        let listen: SocketAddr = get("STILEBASE_LISTEN")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "0.0.0.0:8080".into())
            .trim()
            .parse()
            .map_err(|_| {
                "STILEBASE_LISTEN must be an address and port, like 0.0.0.0:8080".to_string()
            })?;
        Ok(Config {
            key,
            key_problem,
            api_url,
            disabled: switched_on(get("STILEBASE_DISABLED").as_deref()),
            upstream,
            upstream_host,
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
            key_file,
            origin_secrets,
            health_listen: SocketAddr::new(listen.ip(), health_port),
            heartbeat_file: get("STILEBASE_HEARTBEAT_FILE")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            drain_idle: seconds(&get, "STILEBASE_DRAIN_IDLE_S", 65, true)?,
            idle_timeout: seconds(&get, "STILEBASE_IDLE_TIMEOUT_S", 150, false)?,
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
        std::fs::create_dir_all(dir.join("memory")).unwrap();
        let meminfo = dir.join("meminfo");
        std::fs::write(&meminfo, "MemTotal:        8000000 kB\nMemFree: 1 kB\n").unwrap();
        assert_eq!(
            default_hold_budget(&dir, &meminfo),
            8_000_000 * 1024 / 4,
            "the host's"
        );
        std::fs::write(
            dir.join("memory/memory.limit_in_bytes"),
            "9223372036854771712\n",
        )
        .unwrap();
        assert_eq!(
            default_hold_budget(&dir, &meminfo),
            8_000_000 * 1024 / 4,
            "v1 without a limit"
        );
        std::fs::write(dir.join("memory.max"), "max\n").unwrap();
        assert_eq!(
            default_hold_budget(&dir, &meminfo),
            8_000_000 * 1024 / 4,
            "v2 without a limit"
        );
        std::fs::write(dir.join("memory.max"), "536870912\n").unwrap();
        assert_eq!(
            default_hold_budget(&dir, &meminfo),
            128 * 1024 * 1024,
            "the container's"
        );
        assert_eq!(
            default_hold_budget(&dir.join("none"), &dir.join("none")),
            64 * 1024 * 1024
        );
        std::fs::remove_dir_all(dir).unwrap();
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
            vec![a.clone(), b]
        );
        assert!(config(&[up, ("STILEBASE_ORIGIN_SECRETS", "short")]).is_err());
        assert!(config(&[up, ("STILEBASE_ORIGIN_SECRETS", &format!("{a},{a},{a}"))]).is_err());
    }

    #[test]
    fn a_key_file_unless_the_variable_is_set() {
        let up = ("STILEBASE_UPSTREAM", "http://app:3000");
        let c = config(&[up, ("STILEBASE_KEY_FILE", "/run/secrets/key")]).unwrap();
        assert!(c.key.is_none() && c.key_problem.is_none());
        assert_eq!(c.key_file.unwrap(), PathBuf::from("/run/secrets/key"));
        let c = config(&[
            up,
            ("STILEBASE_KEY_FILE", "/k"),
            ("STILEBASE_KEY", "nonsense"),
        ])
        .unwrap();
        assert!(c.key_file.is_none() && c.key_problem.is_some());
        let c = config(&[
            up,
            ("STILEBASE_HEALTH_PORT", "9000"),
            ("STILEBASE_DRAIN_IDLE_S", "0"),
        ])
        .unwrap();
        assert_eq!(c.health_listen.port(), 9000);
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
            c.key.unwrap().gateway_id,
            "8f14e45f-ceea-467a-9575-1e2a5e4c8a01"
        );
        assert_eq!(c.api_url, "http://127.0.0.1:9");
        assert!(c.disabled && !c.assume_https);
        assert!(
            !format!("{:?}", parse_site_key(&key)).contains(&"a".repeat(64)),
            "the secret never reaches a log"
        );
    }
}
