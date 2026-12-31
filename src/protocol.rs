//! The gate's rules, without IO (spec/SPEC.md sections 3, 5, 6, 7 and 10), checked against
//! spec/conformance/vectors.json. The proxy (`proxy.rs`) and the calls to Stilebase (`stilebase.rs`) use these.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::address::normalize_ip;

pub const SETTINGS_VERSION: f64 = 1.0;
pub const MAX_HEADERS: usize = 100;
pub const UNKNOWN_RETRY: u64 = 5;
/// Never sent to Stilebase, whatever the settings say: `strip_headers` adds to these, never removes them.
const ALWAYS_STRIPPED: [&str; 3] = ["cookie", "authorization", "proxy-authorization"];
/// Never taken from Stilebase: hop-by-hop headers and the body's length (the gate sets the real one).
const DROPPED: [&str; 11] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "content-length",
];
/// A path holding any of these may be read by a router as another page: never skipped (section 5).
const FORBIDDEN: [&str; 4] = ["%", ";", "\\", ".."];

/// A list of headers, names as given (or lowercased where the spec says so), in order.
pub type Headers = Vec<(String, String)>;

/// What JavaScript's `trim()` removes, so every gate reads a value the same way.
pub fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// What a gate runs on: `GET /v1/gate/sites/{id}/settings` (section 3; conformance `settings`).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub refresh_seconds: u64,
    pub timeout_ms: u64,
    pub settle_timeout_ms: u64,
    pub breaker_failures: u64,
    pub breaker_open_seconds: u64,
    pub remember_by: Vec<String>,
    pub cache_max_entries: u64,
    pub strip_headers: Vec<String>,
    pub forward_cookies: Vec<String>,
    pub skip_prefixes: Vec<String>,
    pub skip_extensions: Vec<String>,
    pub max_bytes: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: true,
            refresh_seconds: 300,
            timeout_ms: 1000,
            settle_timeout_ms: 65_000,
            breaker_failures: 5,
            breaker_open_seconds: 30,
            remember_by: vec!["client_ip".into(), "user-agent".into(), "path".into()],
            cache_max_entries: 10_000,
            strip_headers: vec![],
            forward_cookies: vec![],
            skip_prefixes: vec![],
            skip_extensions: vec![],
            max_bytes: 10 * 1024 * 1024,
        }
    }
}

/// An integer as JSON carries one (600 or 600.0, as JavaScript reads both); never a boolean.
fn integral(value: Option<&Value>) -> Option<f64> {
    let n = value?.as_f64()?;
    (n.is_finite() && n.fract() == 0.0).then_some(n)
}

/// A positive integer, or `default` (a number too large for the gate is the largest it keeps).
fn positive_integer(value: Option<&Value>, default: u64) -> u64 {
    match integral(value) {
        Some(n) if n > 0.0 => {
            if n >= u64::MAX as f64 {
                u64::MAX
            } else {
                n as u64
            }
        }
        _ => default,
    }
}

/// A list of strings, or `default` (a list holding anything else is of the wrong type).
fn strings(value: Option<&Value>, default: &[String]) -> Vec<String> {
    match value.and_then(Value::as_array) {
        Some(items) if items.iter().all(Value::is_string) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => default.to_vec(),
    }
}

fn object(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

impl Settings {
    /// Settings as Stilebase sent them: None (everyone passes) unless `settings_version` is 1 and `enabled` a boolean;
    /// any other field missing, of the wrong type or (a number) not a positive integer takes its default.
    pub fn parse(value: &Value) -> Option<Settings> {
        let v = value.as_object()?;
        if integral(v.get("settings_version")) != Some(SETTINGS_VERSION) {
            return None;
        }
        let enabled = v.get("enabled")?.as_bool()?;
        let d = Settings::default();
        let breaker = object(v.get("breaker"));
        let skip = object(v.get("skip_paths"));
        let settle = object(v.get("settle_after"));
        let mut remember_by = strings(v.get("remember_by"), &d.remember_by);
        if remember_by.is_empty() {
            remember_by = d.remember_by.clone(); // a key of nothing would let one pass serve everyone
        }
        Some(Settings {
            enabled,
            refresh_seconds: positive_integer(v.get("refresh_seconds"), d.refresh_seconds),
            timeout_ms: positive_integer(v.get("timeout_ms"), d.timeout_ms),
            settle_timeout_ms: positive_integer(v.get("settle_timeout_ms"), d.settle_timeout_ms),
            breaker_failures: positive_integer(breaker.get("failures"), d.breaker_failures),
            breaker_open_seconds: positive_integer(
                breaker.get("open_seconds"),
                d.breaker_open_seconds,
            ),
            remember_by,
            cache_max_entries: positive_integer(v.get("cache_max_entries"), d.cache_max_entries),
            strip_headers: strings(v.get("strip_headers"), &[]),
            forward_cookies: strings(v.get("forward_cookies"), &[]),
            skip_prefixes: strings(skip.get("prefixes"), &[]),
            skip_extensions: strings(skip.get("extensions"), &[]),
            max_bytes: positive_integer(settle.get("max_bytes"), d.max_bytes),
        })
    }

    /// The settings as conformance `settings` writes them, every default filled in.
    pub fn read(&self) -> Value {
        json!({
            "settings_version": 1,
            "enabled": self.enabled,
            "refresh_seconds": self.refresh_seconds,
            "timeout_ms": self.timeout_ms,
            "settle_timeout_ms": self.settle_timeout_ms,
            "breaker": {"failures": self.breaker_failures, "open_seconds": self.breaker_open_seconds},
            "remember_by": self.remember_by,
            "cache_max_entries": self.cache_max_entries,
            "strip_headers": self.strip_headers,
            "forward_cookies": self.forward_cookies,
            "skip_paths": {"prefixes": self.skip_prefixes, "extensions": self.skip_extensions},
            "settle_after": {"max_bytes": self.max_bytes},
        })
    }
}

/// A visitor's request as the gate forwards it to Stilebase.
#[derive(Clone, Debug, Default)]
pub struct GateRequest {
    pub method: String,
    /// The path with the query, as received (never the host).
    pub path: String,
    pub scheme: String,
    /// Every header as received, in order, names in any case.
    pub headers: Headers,
    /// The visitor's address, as far as it can be trusted.
    pub ip: Option<String>,
    /// The `Host` the request came to (an install key reports and proves it, section 11).
    pub host: Option<String>,
}

impl GateRequest {
    /// A header's value, repeated ones joined with ", "; None when it's missing.
    pub fn header(&self, name: &str) -> Option<String> {
        let found: Vec<&str> = self
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect();
        (!found.is_empty()).then(|| found.join(", "))
    }

    /// The payment the request carries (`PAYMENT-SIGNATURE`, or v1's `X-PAYMENT`), when not empty.
    pub fn payment(&self) -> Option<String> {
        ["payment-signature", "x-payment"]
            .iter()
            .filter_map(|name| self.header(name))
            .find(|v| !js_trim(v).is_empty())
    }

    /// Whether a header names a page other than the address asked for (section 5): Stilebase decides. Some servers take
    /// the page from these headers, `X_Original_URL` and `X.Original.URL` being the same name to them.
    pub fn names_another_page(&self) -> bool {
        let path = self.rooted_path();
        self.headers.iter().any(|(name, value)| {
            let name: String = name
                .to_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            (name == "x-original-url" || name == "x-rewrite-url") && *value != path
        })
    }

    fn rooted_path(&self) -> String {
        if self.path.starts_with('/') {
            self.path.clone()
        } else {
            format!("/{}", self.path)
        }
    }
}

/// Whether a path is passed without asking (section 5): matched as received, never decoded, and never when it holds
/// anything a router might read as another page.
pub fn skipped(path: &str, prefixes: &[String], extensions: &[String]) -> bool {
    if path.contains('#') {
        return false; // no client sends one, and servers differ on what follows it
    }
    let raw = path.split('?').next().unwrap_or("");
    if FORBIDDEN.iter().any(|t| raw.contains(t))
        || raw.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
    {
        return false;
    }
    let lowered = raw.to_lowercase();
    if prefixes
        .iter()
        .any(|p| !p.is_empty() && lowered.starts_with(&p.to_lowercase()))
    {
        return true;
    }
    let segment = lowered.rsplit('/').next().unwrap_or("");
    extensions.iter().any(|ext| {
        let ext = ext.to_lowercase();
        !ext.is_empty() && segment.ends_with(&ext) && segment.chars().count() > ext.chars().count()
    })
}

/// The SHA-256 (lowercase hex) of the `remember_by` fields joined with "\n"; a missing value is empty.
pub fn remember_key(request: &GateRequest, remember_by: &[String]) -> String {
    let path = request.rooted_path();
    let ip = normalize_ip(request.ip.as_deref()).unwrap_or_default();
    let joined: Vec<String> = remember_by
        .iter()
        .map(|name| match name.as_str() {
            "client_ip" => ip.clone(),
            "path" => path.clone(),
            other => request.header(other).unwrap_or_default(),
        })
        .collect();
    hex::encode(Sha256::digest(joined.join("\n").as_bytes()))
}

/// What `decide` is sent (section 6, step 4): never the body, the cookies (but `forward_cookies`) or credentials.
pub fn decide_body(request: &GateRequest, settings: &Settings, assume_https: bool) -> Value {
    let stripped: Vec<String> = settings
        .strip_headers
        .iter()
        .map(|n| n.to_lowercase())
        .chain(ALWAYS_STRIPPED.iter().map(|n| n.to_string()))
        .collect();
    let headers: Vec<Value> = request
        .headers
        .iter()
        .map(|(n, v)| (n.to_lowercase(), v))
        .filter(|(n, _)| !stripped.contains(n))
        .take(MAX_HEADERS)
        .map(|(n, v)| json!([n, v]))
        .collect();
    let mut cookies = Map::new();
    let mut credentials = false;
    for (name, value) in &request.headers {
        let lowered = name.to_lowercase();
        if lowered == "cookie" || lowered == "authorization" {
            credentials = true;
        }
        if lowered == "cookie" {
            for part in value.split(';') {
                if let Some((cookie, content)) = part.split_once('=') {
                    let cookie = js_trim(cookie);
                    if settings.forward_cookies.iter().any(|c| c == cookie)
                        && !cookies.contains_key(cookie)
                    {
                        cookies.insert(
                            cookie.to_string(),
                            Value::String(js_trim(content).to_string()),
                        );
                    }
                }
            }
        }
    }
    let scheme = if assume_https {
        "https".to_string()
    } else if request.scheme.is_empty() {
        "http".to_string()
    } else {
        request.scheme.to_lowercase()
    };
    json!({
        "request": {"method": request.method.to_uppercase(), "scheme": scheme, "path": request.rooted_path()},
        "client_ip": normalize_ip(request.ip.as_deref()),
        "headers": headers,
        "cookies": cookies,
        "credentials": credentials,
    })
}

/// An answer the gate sends itself, or Stilebase's `respond`.
#[derive(Clone, Debug, PartialEq)]
pub struct Respond {
    pub status: u16,
    /// Names lowercased.
    pub headers: Headers,
    pub body: Vec<u8>,
}

/// What to do with a request.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Let it through: set `response_headers` on the site's answer; hold the answer (up to `hold` bytes) and settle.
    Pass {
        response_headers: Headers,
        hold: Option<u64>,
    },
    Respond(Respond),
}

pub const PASS: Decision = Decision::Pass {
    response_headers: Vec::new(),
    hold: None,
};

/// `decide`'s (or `settle`'s) answer, read (section 6 step 5). `usable` false: anything the gate doesn't understand.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub usable: bool,
    pub decision: Decision,
    pub remember_seconds: Option<f64>,
}

pub const UNUSABLE: Answer = Answer {
    usable: false,
    decision: PASS,
    remember_seconds: None,
};

/// Whether an answer with this status carries a body (never 204, 205 or 304, whoever answered).
pub fn body_allowed(status: u16) -> bool {
    !matches!(status, 204 | 205 | 304)
}

/// The site's headers, then each overlay's: a header in an overlay replaces every header of the same name
/// (case-insensitive) where the first of them stood, or comes last; names lowercased. Later overlays win.
pub fn merge_headers(site: &[(String, String)], overlays: &[&[(String, String)]]) -> Headers {
    let mut merged: Headers = site
        .iter()
        .map(|(n, v)| (n.to_lowercase(), v.clone()))
        .collect();
    for overlay in overlays {
        for (name, value) in overlay.iter() {
            let lowered = name.to_lowercase();
            match merged.iter().position(|(n, _)| *n == lowered) {
                None => merged.push((lowered, value.clone())),
                Some(first) => {
                    merged[first] = (lowered.clone(), value.clone());
                    let mut i = 0;
                    merged.retain(|(n, _)| {
                        let keep = i == first || *n != lowered;
                        i += 1;
                        keep
                    });
                }
            }
        }
    }
    merged
}

/// Stilebase's `respond`: its status, headers and body, plus `Cache-Control: no-store` (replacing any).
pub fn respond(status: u16, headers: &[(String, String)], body: &[u8]) -> Respond {
    let no_store = [("cache-control".to_string(), "no-store".to_string())];
    let sent = merge_headers(headers, &[&no_store]);
    Respond {
        status,
        headers: sent,
        body: if body_allowed(status) {
            body.to_vec()
        } else {
            vec![]
        },
    }
}

fn gate_answer(status: u16, error: &str, extra: &[(&str, &str)]) -> Respond {
    let mut headers: Headers = vec![
        ("content-type".into(), "application/json".into()),
        ("cache-control".into(), "no-store".into()),
    ];
    headers.extend(extra.iter().map(|(n, v)| (n.to_string(), v.to_string())));
    Respond {
        status,
        headers,
        body: json!({ "error": error }).to_string().into_bytes(),
    }
}

/// A payment whose outcome isn't known: the agent may retry; it's never told it wasn't charged.
pub fn unknown_payment(retry_after: u64) -> Respond {
    gate_answer(
        503,
        "payment_outcome_unknown",
        &[("retry-after", &retry_after.to_string())],
    )
}

/// A paid answer the proxy can't hold (too large, a protocol switch): not settled; `503` without `Retry-After`
/// (section 12: never `502` for a paid request).
pub fn not_payable() -> Respond {
    gate_answer(503, "answer_not_payable", &[])
}

/// The site couldn't be reached, for a request that may go around the gate (section 12).
pub fn unreachable() -> Respond {
    gate_answer(
        502,
        "site_unreachable",
        &[("stilebase-gate", "unreachable")],
    )
}

/// Any other failure of the gate's or the site's, before an answer started (section 12).
pub fn gate_failed() -> Respond {
    gate_answer(503, "gate_failed", &[("retry-after", "5")])
}

fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c))
}

/// Stilebase's headers a gate may send: a name that's an HTTP token, a value of printable ASCII only, without leading
/// or trailing spaces; never a hop-by-hop header or Content-Length. Anything else is left out.
pub fn valid_headers(headers: &Map<String, Value>) -> Headers {
    headers
        .iter()
        .filter_map(|(n, v)| v.as_str().map(|v| (n, v)))
        .filter(|(n, v)| {
            is_token(n)
                && v.chars().all(|c| (' '..='~').contains(&c))
                && v.trim_matches(' ') == *v
                && !DROPPED.contains(&n.to_lowercase().as_str())
        })
        .map(|(n, v)| (n.clone(), v.to_string()))
        .collect()
}

fn string_map(value: &Value) -> Option<&Map<String, Value>> {
    value
        .as_object()
        .filter(|m| m.values().all(Value::is_string))
}

/// What a `decide` (or `settle`) answer tells the gate to do (section 6 step 5; conformance `answers`).
pub fn read_answer(status: u16, body: &Value) -> Answer {
    let Some(body) = body.as_object().filter(|_| status == 200) else {
        return UNUSABLE;
    };
    let usable = |decision| Answer {
        usable: true,
        decision,
        remember_seconds: None,
    };
    match body.get("action").and_then(Value::as_str) {
        Some("respond") => {
            let code = integral(body.get("status")).filter(|c| (200.0..=599.0).contains(c));
            let empty = Map::new();
            let headers = match body.get("headers") {
                None | Some(Value::Null) => Some(&empty),
                Some(h) => string_map(h),
            };
            let content = match body.get("body") {
                None => Some(""),
                Some(b) => b.as_str(),
            };
            match (code, headers, content) {
                (Some(code), Some(headers), Some(content)) => usable(Decision::Respond(respond(
                    code as u16,
                    &valid_headers(headers),
                    content.as_bytes(),
                ))),
                _ => UNUSABLE,
            }
        }
        Some("unknown_payment") => {
            let retry = integral(body.get("retry_after")).filter(|r| (1.0..=3600.0).contains(r));
            usable(Decision::Respond(unknown_payment(
                retry.map_or(UNKNOWN_RETRY, |r| r as u64),
            )))
        }
        Some("pass") => {
            let empty = Value::Object(Map::new());
            let Some(response_headers) = string_map(body.get("response_headers").unwrap_or(&empty))
            else {
                return UNUSABLE;
            };
            let hold = match body.get("settle_after") {
                None => None,
                Some(settle) => {
                    match integral(settle.as_object().and_then(|s| s.get("max_bytes")))
                        .filter(|n| *n > 0.0)
                    {
                        Some(n) => Some(if n >= u64::MAX as f64 {
                            u64::MAX
                        } else {
                            n as u64
                        }),
                        None => return UNUSABLE,
                    }
                }
            };
            let remember = body
                .get("remember")
                .and_then(Value::as_object)
                .and_then(|r| integral(r.get("seconds")))
                .filter(|s| *s > 0.0);
            Answer {
                usable: true,
                decision: Decision::Pass {
                    response_headers: valid_headers(response_headers),
                    hold,
                },
                remember_seconds: remember,
            }
        }
        _ => UNUSABLE,
    }
}

/// What the site answered a paid request (section 7, step 3).
/// The receipt of what was delivered: the answer's status, its body's size and SHA-256, over the pieces it was held in.
pub fn delivery(status: u16, body: &[bytes::Bytes]) -> Value {
    let mut digest = Sha256::new();
    for piece in body {
        digest.update(piece);
    }
    let size: usize = body.iter().map(bytes::Bytes::len).sum();
    json!({"status": status, "size": size, "sha256": hex::encode(digest.finalize())})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receipt_over_pieces_is_the_whole_bodys() {
        let whole = delivery(200, &[bytes::Bytes::from_static(b"the whole page")]);
        let pieces = delivery(
            200,
            &[
                bytes::Bytes::from_static(b"the "),
                bytes::Bytes::from_static(b"whole "),
                bytes::Bytes::new(),
                bytes::Bytes::from_static(b"page"),
            ],
        );
        assert_eq!(whole, pieces);
        assert_eq!(whole["size"], 14);
    }
    use crate::conformance::vectors;

    fn texts(value: &Value) -> Vec<String> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    fn pairs(value: &Value) -> Headers {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p[0].as_str().unwrap().to_string(),
                    p[1].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn settings_example() -> Settings {
        let example: Value =
            serde_json::from_str(include_str!("../spec/conformance/settings.example.json"))
                .unwrap();
        Settings::parse(&example).unwrap()
    }

    #[test]
    fn settings() {
        for case in vectors()["settings"]["cases"].as_array().unwrap() {
            let read = Settings::parse(&case["body"])
                .map(|s| s.read())
                .unwrap_or(Value::Null);
            assert_eq!(read, case["read"], "{}", case["name"]);
        }
    }

    #[test]
    fn skip_paths() {
        let section = &vectors()["skip_paths"];
        let prefixes = texts(&section["skip_paths"]["prefixes"]);
        let extensions = texts(&section["skip_paths"]["extensions"]);
        for case in section["cases"].as_array().unwrap() {
            let path = case["path"].as_str().unwrap();
            assert_eq!(
                skipped(path, &prefixes, &extensions),
                case["skip"].as_bool().unwrap(),
                "{path}"
            );
        }
    }

    #[test]
    fn remember_keys() {
        let remember_by = Settings::default().remember_by;
        for case in vectors()["remember_keys"]["cases"].as_array().unwrap() {
            let mut headers = vec![];
            if let Some(ua) = case["user_agent"].as_str() {
                headers.push(("User-Agent".to_string(), ua.to_string()));
            }
            let request = GateRequest {
                method: "GET".into(),
                path: case["path"].as_str().unwrap().into(),
                headers,
                ip: case["client_ip"].as_str().map(str::to_string),
                ..Default::default()
            };
            assert_eq!(
                remember_key(&request, &remember_by),
                case["key"].as_str().unwrap()
            );
        }
    }

    #[test]
    fn decide_bodies() {
        let settings = settings_example();
        for case in vectors()["decide_bodies"]["cases"].as_array().unwrap() {
            let r = &case["request"];
            let request = GateRequest {
                method: r["method"].as_str().unwrap().into(),
                path: r["path"].as_str().unwrap().into(),
                scheme: r["scheme"].as_str().unwrap().into(),
                headers: pairs(&r["headers"]),
                ip: r["client_ip"].as_str().map(str::to_string),
                host: None,
            };
            let mut body = decide_body(&request, &settings, r["assume_https"].as_bool().unwrap());
            // `edge` is only on platforms that report it (Cloudflare): a proxy never sends it.
            let mut expected = case["body"].clone();
            expected.as_object_mut().unwrap().remove("edge");
            body.as_object_mut().unwrap().remove("edge");
            assert_eq!(body, expected, "{}", case["name"]);
        }
    }

    #[test]
    fn answers() {
        for case in vectors()["answers"]["cases"].as_array().unwrap() {
            let name = &case["name"];
            let answer = read_answer(case["http_status"].as_u64().unwrap() as u16, &case["body"]);
            let outcome = match &answer.decision {
                _ if !answer.usable => "unusable",
                Decision::Pass { hold: Some(_), .. } => "settle_after",
                Decision::Pass { .. } => "pass",
                Decision::Respond(r)
                    if r.status == 503 && r.body.starts_with(b"{\"error\":\"payment_outcome") =>
                {
                    "unknown_payment"
                }
                Decision::Respond(_) => "respond",
            };
            let no_payment = if answer.usable { outcome } else { "pass" };
            let with_payment = if answer.usable {
                outcome
            } else {
                "unknown_payment"
            };
            assert_eq!(no_payment, case["no_payment"].as_str().unwrap(), "{name}");
            assert_eq!(
                with_payment,
                case["with_payment"].as_str().unwrap(),
                "{name}"
            );
            if let Some(seconds) = case.get("remember_seconds") {
                assert_eq!(answer.remember_seconds, seconds.as_f64(), "{name}");
            }
            match &answer.decision {
                Decision::Respond(r) => {
                    if let Some(expected) = case.get("respond") {
                        assert_eq!(
                            r.status as u64,
                            expected["status"].as_u64().unwrap(),
                            "{name}"
                        );
                        assert_eq!(
                            r.body,
                            expected["body"].as_str().unwrap().as_bytes(),
                            "{name}"
                        );
                    }
                    if let Some(expected) = case.get("headers") {
                        let got: Map<String, Value> = r
                            .headers
                            .iter()
                            .map(|(n, v)| (n.clone(), Value::String(v.clone())))
                            .collect();
                        assert_eq!(Value::Object(got), *expected, "{name}");
                    }
                    if let Some(retry) = case.get("retry_after").and_then(Value::as_u64) {
                        let header = r.headers.iter().find(|(n, _)| n == "retry-after").unwrap();
                        assert_eq!(header.1, retry.to_string(), "{name}");
                    }
                }
                Decision::Pass {
                    response_headers, ..
                } => {
                    if let Some(expected) = case.get("response_headers") {
                        let got: Map<String, Value> = response_headers
                            .iter()
                            .map(|(n, v)| (n.clone(), Value::String(v.clone())))
                            .collect();
                        assert_eq!(Value::Object(got), *expected, "{name}");
                    }
                }
            }
        }
    }

    #[test]
    fn answers_sent() {
        let section = &vectors()["answers_sent"];
        for case in section["merges"].as_array().unwrap() {
            let overlays: Vec<Headers> = case["overlays"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| {
                    o.as_object()
                        .unwrap()
                        .iter()
                        .map(|(n, v)| (n.clone(), v.as_str().unwrap().to_string()))
                        .collect()
                })
                .collect();
            let refs: Vec<&[(String, String)]> = overlays.iter().map(Vec::as_slice).collect();
            assert_eq!(
                merge_headers(&pairs(&case["site"]), &refs),
                pairs(&case["sent"])
            );
        }
        for case in section["body_allowed"].as_array().unwrap() {
            let status = case["status"].as_u64().unwrap() as u16;
            assert_eq!(
                body_allowed(status),
                case["allowed"].as_bool().unwrap(),
                "{status}"
            );
        }
        let expected = &section["gate_answers"]["unknown_payment"];
        let sent = unknown_payment(5);
        assert_eq!(sent.status as u64, expected["status"].as_u64().unwrap());
        assert_eq!(sent.body, expected["body"].as_str().unwrap().as_bytes());
        for (name, value) in expected["headers"].as_object().unwrap() {
            assert!(
                sent.headers
                    .contains(&(name.clone(), value.as_str().unwrap().to_string())),
                "{name}"
            );
        }
    }

    #[test]
    fn proxy_answers() {
        let section = &vectors()["proxy_answers"];
        for (name, sent) in [
            ("not_payable", not_payable()),
            ("unreachable", unreachable()),
            ("gate_failed", gate_failed()),
        ] {
            let expected = &section[name];
            assert_eq!(
                sent.status as u64,
                expected["status"].as_u64().unwrap(),
                "{name}"
            );
            assert_eq!(
                sent.body,
                expected["body"].as_str().unwrap().as_bytes(),
                "{name}"
            );
            let got: Map<String, Value> = sent
                .headers
                .iter()
                .map(|(n, v)| (n.clone(), Value::String(v.clone())))
                .collect();
            assert_eq!(Value::Object(got), expected["headers"], "{name}");
        }
    }
}
