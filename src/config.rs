//! The gate's configuration, from environment variables (README.md, "Configuration").

use std::net::SocketAddr;
use std::time::Duration;

use http::Uri;

use crate::address::{parse_networks, Network};
use crate::signing::{parse_site_key, SiteKey};

pub const DEFAULT_API_URL: &str = "https://stilebase.com";

#[derive(Clone, Debug)]
pub struct Config {
    /// The site key; None: every request passes (and the gate says why at start).
    pub key: Option<SiteKey>,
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
    /// On SIGTERM, how long requests under way are given to finish.
    pub drain: Duration,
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
        let key_problem = match (&key, raw_key.trim().is_empty()) {
            (Some(_), _) => None,
            (None, true) => Some("STILEBASE_KEY isn't set: every request passes"),
            (None, false) => Some("STILEBASE_KEY isn't a site key (sbk_…): every request passes"),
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
        let hold_budget_bytes =
            match get("STILEBASE_HOLD_BUDGET_BYTES").filter(|v| !v.trim().is_empty()) {
                None => 64 * 1024 * 1024,
                Some(v) => v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|b| *b > 0)
                    .ok_or("STILEBASE_HOLD_BUDGET_BYTES must be a positive number of bytes")?,
            };
        let listen = get("STILEBASE_LISTEN")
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
            upstream_timeout: millis(&get, "STILEBASE_UPSTREAM_TIMEOUT_MS", 60_000)?,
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
            drain: millis(&get, "STILEBASE_DRAIN_MS", 30_000)?,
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
