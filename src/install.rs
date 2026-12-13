//! Install keys (spec/SPEC.md section 11), the parts without IO: the key, the reported host, the listed domains, the
//! proof and enroll answers. `gate.rs` does the enrolling.

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

use crate::protocol::js_trim;
use crate::signing::{parse_site_key, same_secret, SiteKey};

pub const PROOF_PATH: &str = "/.well-known/stilebase-verify.txt";
const STATUSES: [&str; 6] = [
    "ready",
    "verifying",
    "failed",
    "ignored",
    "claimed",
    "waiting",
];
pub const MIN_RETRY_SECONDS: u64 = 30;
pub const UNREADABLE_RETRY_SECONDS: u64 = 60;
/// A day: a later `retry_seconds` is read as a day.
pub const MAX_RETRY_SECONDS: u64 = 86_400;
/// `STILEBASE_DOMAINS`: entries past these are ignored.
pub const MAX_DOMAINS: usize = 50;

/// An install key, read: the key's id (as a UUID) and its secret (`sbisec_` + 64 hex).
#[derive(Clone, PartialEq, Eq)]
pub struct InstallKey {
    pub key_id: String,
    pub secret: String,
}

impl std::fmt::Debug for InstallKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // the secret never reaches a log line
        f.debug_struct("InstallKey")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

/// Either key a gate runs on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Site(SiteKey),
    Install(InstallKey),
}

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `sbi_` + 32 lowercase hex (the key's id) + `_` + 64 lowercase hex; surrounding whitespace ignored.
pub fn parse_install_key(key: &str) -> Option<InstallKey> {
    let rest = js_trim(key).strip_prefix("sbi_")?;
    let (id, secret) = rest.split_once('_')?;
    if !lower_hex(id, 32) || !lower_hex(secret, 64) {
        return None;
    }
    Some(InstallKey {
        key_id: format!(
            "{}-{}-{}-{}-{}",
            &id[0..8],
            &id[8..12],
            &id[12..16],
            &id[16..20],
            &id[20..32]
        ),
        secret: format!("sbisec_{secret}"),
    })
}

/// A site key or an install key; None when the value is neither.
pub fn parse_key(key: &str) -> Option<Key> {
    parse_site_key(key)
        .map(Key::Site)
        .or_else(|| parse_install_key(key).map(Key::Install))
}

/// A request's host as the gate reports it: trimmed, lowercased, a default port and then a trailing dot dropped.
pub fn normalize_host(host: &str) -> String {
    let mut value = js_trim(host).to_lowercase();
    for port in [":443", ":80"] {
        if value.ends_with(port)
            && (!value.starts_with('[') || value.ends_with(&format!("]{port}")))
        {
            value.truncate(value.len() - port.len());
            break;
        }
    }
    if !value.starts_with('[') && value.split(':').count() == 2 {
        let (name, port) = value.split_once(':').unwrap_or_default();
        return format!("{}:{port}", name.trim_end_matches('.'));
    }
    value.trim_end_matches('.').to_string()
}

fn domain_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    let edge = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    !bytes.is_empty()
        && bytes.len() <= 63
        && edge(&bytes[0])
        && edge(&bytes[bytes.len() - 1])
        && bytes.iter().all(|b| edge(b) || *b == b'-')
}

/// `STILEBASE_DOMAIN`: a bare domain (lowercased), or None when it isn't one.
pub fn bare_domain(value: &str) -> Option<String> {
    let domain = js_trim(value).to_lowercase();
    if domain.is_empty() || domain.len() > 253 {
        return None;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    (labels.len() >= 2 && labels.iter().all(|l| domain_label(l))).then_some(domain)
}

/// `STILEBASE_DOMAINS`: the listed bare domains (lowercased, each once, at most `MAX_DOMAINS`), from entries
/// separated by commas and/or whitespace, and how many entries were ignored (not bare domains, or past the last).
pub fn parse_domains<'a>(values: impl IntoIterator<Item = &'a str>) -> (Vec<String>, usize) {
    let mut domains: Vec<String> = Vec::new();
    let mut ignored = 0;
    for value in values {
        for entry in value.split(|c: char| c == ',' || c.is_whitespace() || c == '\u{feff}') {
            if entry.is_empty() {
                continue;
            }
            match bare_domain(entry) {
                Some(domain) if domains.contains(&domain) => {}
                Some(domain) if domains.len() < MAX_DOMAINS => domains.push(domain),
                _ => ignored += 1,
            }
        }
    }
    (domains, ignored)
}

/// The `www.` twin: `www.a.com` for `a.com`, `a.com` for `www.a.com`.
pub fn twin(host: &str) -> String {
    host.strip_prefix("www.")
        .map_or_else(|| format!("www.{host}"), str::to_string)
}

/// The listed domain a request's host is: the host normalized (any port dropped) when listed, else its twin when
/// that is; None otherwise.
pub fn listed_domain(host: &str, domains: &[String]) -> Option<String> {
    let normal = normalize_host(host);
    let name = if normal.starts_with('[') {
        normal
    } else {
        normal
            .split(':')
            .next()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_string()
    };
    if name.is_empty() {
        return None;
    }
    if domains.contains(&name) {
        return Some(name);
    }
    let twin = twin(&name);
    domains.contains(&twin).then_some(twin)
}

pub fn hmac_hex(secret: &str, text: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(text.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// A query parameter's value, percent-decoded (`+` a space); None when absent or not UTF-8.
fn query_value(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode(key).as_deref() == Some(name) {
            return decode(value);
        }
    }
    None
}

fn decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// The body of the proof's answer when `target` (the path with its query) is a valid challenge for `host`; None
/// otherwise (the request goes on).
pub fn proof_answer(secret: &str, host: &str, method: &str, target: &str) -> Option<String> {
    let method = method.to_ascii_uppercase();
    if (method != "GET" && method != "HEAD") || host.is_empty() {
        return None;
    }
    let (path, query) = target.split_once('?')?;
    if path != PROOF_PATH {
        return None;
    }
    let n = query_value(query, "n")?;
    let s = query_value(query, "s")?;
    let nonce_ok = (1..=128).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !nonce_ok || !lower_hex(&s, 64) {
        return None;
    }
    let expected = hmac_hex(secret, &format!("challenge:{host}:{n}"));
    if !same_secret(s.as_bytes(), expected.as_bytes()) {
        return None;
    }
    Some(format!(
        "stilebase-verify={}",
        hmac_hex(secret, &format!("verify:{host}:{n}"))
    ))
}

/// A site an enroll answer names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollSite {
    pub host: String,
    pub key: SiteKey,
}

/// An enroll answer, read (SPEC section 11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnrollAnswer {
    pub primary: Option<EnrollSite>,
    /// With `ready`: the reported host's own site.
    pub own: Option<SiteKey>,
    /// The key's live sites for the listed domains (readable entries only).
    pub sites: Vec<EnrollSite>,
    pub ask_again_seconds: u64,
    /// False: not a JSON object with a known `status`, a failed call (its wait holds every enroll call of the key).
    pub readable: bool,
}

pub fn read_enroll_answer(document: &Value) -> EnrollAnswer {
    let status = document.get("status").and_then(Value::as_str);
    let Some(status) = status.filter(|s| STATUSES.contains(s)) else {
        return EnrollAnswer {
            primary: None,
            own: None,
            sites: vec![],
            ask_again_seconds: UNREADABLE_RETRY_SECONDS,
            readable: false,
        };
    };
    let ask_again_seconds = match document.get("retry_seconds").and_then(Value::as_f64) {
        Some(n) if n.is_finite() => {
            (n.ceil().max(MIN_RETRY_SECONDS as f64)).min(MAX_RETRY_SECONDS as f64) as u64
        }
        _ => UNREADABLE_RETRY_SECONDS,
    };
    let sites = document
        .get("sites")
        .and_then(Value::as_array)
        .map(|sites| sites.iter().filter_map(site_of).collect())
        .unwrap_or_default();
    EnrollAnswer {
        primary: document.get("primary").and_then(site_of),
        own: (status == "ready").then(|| key_of(document)).flatten(),
        sites,
        ask_again_seconds,
        readable: true,
    }
}

/// The site key an object names, when its `site_key` is one for its `gateway_id`.
fn key_of(value: &Value) -> Option<SiteKey> {
    let key = parse_site_key(value.get("site_key")?.as_str()?)?;
    let gateway = value.get("gateway_id")?.as_str()?;
    (key.gateway_id == gateway.to_lowercase()).then_some(key)
}

fn site_of(value: &Value) -> Option<EnrollSite> {
    let host = value.get("host")?.as_str()?.to_string();
    Some(EnrollSite {
        host,
        key: key_of(value)?,
    })
}

/// A listed domain's entry in an answer's `sites`: that very domain's, never its twin's.
pub fn site_for<'a>(sites: &'a [EnrollSite], domain: &str) -> Option<&'a EnrollSite> {
    sites.iter().find(|s| s.host == domain)
}

/// A failed enroll call's wait: the answer's `Retry-After` (30 to 3600), else 60, or 3600 after a `401`.
pub fn failed_retry_seconds(status: u16, retry_after: Option<&str>) -> u64 {
    let given = retry_after
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .map(|v| v.parse::<u64>().unwrap_or(u64::MAX));
    match given {
        Some(seconds) => seconds.clamp(MIN_RETRY_SECONDS, 3600),
        None if status == 401 => 3600,
        None => UNREADABLE_RETRY_SECONDS,
    }
}

/// A random nonce for an enroll call: 32 lowercase hex.
pub fn new_nonce() -> String {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .expect("the system's random numbers");
    hex::encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::vectors;

    fn strings(value: &Value) -> Vec<String> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn install_keys() {
        let keys = &vectors()["install_keys"];
        for case in keys["valid"].as_array().unwrap() {
            let key = parse_install_key(case["key"].as_str().unwrap()).unwrap();
            assert_eq!(key.key_id, case["key_id"].as_str().unwrap());
            assert_eq!(key.secret, case["secret"].as_str().unwrap());
            assert!(matches!(
                parse_key(case["key"].as_str().unwrap()),
                Some(Key::Install(_))
            ));
        }
        for key in keys["invalid"].as_array().unwrap() {
            assert!(parse_install_key(key.as_str().unwrap()).is_none(), "{key}");
        }
        assert!(!format!(
            "{:?}",
            parse_install_key(keys["valid"][0]["key"].as_str().unwrap())
        )
        .contains("sbisec"));
    }

    #[test]
    fn install_hosts() {
        let hosts = &vectors()["install_hosts"];
        for case in hosts["from_request"].as_array().unwrap() {
            assert_eq!(
                normalize_host(case["host"].as_str().unwrap()),
                case["reported"].as_str().unwrap(),
                "{case}"
            );
        }
        for case in hosts["domain_setting"]["valid"].as_array().unwrap() {
            assert_eq!(
                bare_domain(case["value"].as_str().unwrap()).as_deref(),
                case["reported"].as_str()
            );
        }
        for value in hosts["domain_setting"]["invalid"].as_array().unwrap() {
            assert!(bare_domain(value.as_str().unwrap()).is_none(), "{value}");
        }
        for case in hosts["domains_setting"].as_array().unwrap() {
            let value = &case["value"];
            let (domains, ignored) = match value {
                Value::String(s) => parse_domains([s.as_str()]),
                Value::Array(a) => {
                    // a non-string entry is one ignored
                    let strings: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                    let (domains, ignored) = parse_domains(strings);
                    (
                        domains,
                        ignored + a.iter().filter(|v| !v.is_string()).count(),
                    )
                }
                _ => unreachable!(),
            };
            assert_eq!(domains, strings(&case["domains"]), "{case}");
            assert_eq!(ignored as u64, case["ignored"].as_u64().unwrap(), "{case}");
        }
        let listed = &hosts["listed"];
        let domains = strings(&listed["domains"]);
        for case in listed["cases"].as_array().unwrap() {
            assert_eq!(
                listed_domain(case["host"].as_str().unwrap(), &domains).as_deref(),
                case["listed"].as_str(),
                "{case}"
            );
        }
    }

    #[test]
    fn challenges() {
        let challenges = &vectors()["challenges"];
        let secret = challenges["answered"][0]["secret"].as_str().unwrap();
        for case in challenges["answered"].as_array().unwrap() {
            let target = format!(
                "{PROOF_PATH}?n={}&s={}",
                case["n"].as_str().unwrap(),
                case["s"].as_str().unwrap()
            );
            let host = case["host"].as_str().unwrap();
            assert_eq!(
                proof_answer(case["secret"].as_str().unwrap(), host, "GET", &target).as_deref(),
                case["body"].as_str()
            );
            assert!(proof_answer(secret, host, "HEAD", &target).is_some());
            assert!(proof_answer(secret, host, "POST", &target).is_none());
        }
        for case in challenges["passed_to_site"].as_array().unwrap() {
            let query = case["query"].as_str().unwrap();
            let target = if query.is_empty() {
                PROOF_PATH.to_string()
            } else {
                format!("{PROOF_PATH}?{query}")
            };
            assert!(
                proof_answer(secret, case["host"].as_str().unwrap(), "GET", &target).is_none(),
                "{case}"
            );
        }
    }

    #[test]
    fn enroll_answers() {
        for case in vectors()["enroll_answers"].as_array().unwrap() {
            let answer = read_enroll_answer(&case["answer"]);
            let expected = case["site_key"].as_str().and_then(parse_site_key);
            assert_eq!(answer.primary.map(|p| p.key), expected, "{case}");
            assert_eq!(
                answer.ask_again_seconds,
                case["ask_again_seconds"].as_u64().unwrap(),
                "{case}"
            );
        }
    }

    #[test]
    fn enroll_sites() {
        for case in vectors()["enroll_sites"].as_array().unwrap() {
            let answer = read_enroll_answer(&case["answer"]);
            let domains = strings(&case["domains"]);
            let expected = case["sites"].as_object().unwrap();
            for domain in &domains {
                let got = site_for(&answer.sites, domain).map(|s| s.key.gateway_id.clone());
                assert_eq!(
                    got.as_deref(),
                    expected.get(domain).and_then(Value::as_str),
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn failed_calls_wait() {
        assert_eq!(failed_retry_seconds(503, Some("120")), 120);
        assert_eq!(failed_retry_seconds(503, Some("5")), 30);
        assert_eq!(failed_retry_seconds(503, Some("99999")), 3600);
        assert_eq!(failed_retry_seconds(503, None), 60);
        assert_eq!(failed_retry_seconds(401, None), 3600);
        assert_eq!(failed_retry_seconds(503, Some("soon")), 60);
        let (a, b) = (new_nonce(), new_nonce());
        assert!(lower_hex(&a, 32) && a != b);
    }
}
