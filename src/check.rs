//! `stilebase-gate check [URL]`: the install check. Where the gate runs (`docker exec`, `kubectl exec`, on the
//! instance), it reads the gate's own health checks: a key, Stilebase reached, connected, the site behind it reached.
//! Given the public URL of a page that costs something, it also asks what visitors get there: a person the page,
//! Stilebase's test agent (`StilebaseCheck`) the `402` (in watch mode too), even right after a person (no cache in
//! front), a forged payment never the page, and spellings that a cache or a path rule in front could take for another
//! page (`;x.css`, the path's case changed) the `402` too. Each finding is a line, `ok` or `fail`, with what to do.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderMap, Request, Uri};
use http_body_util::Empty;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::TokioExecutor;
use serde_json::{json, Value};

/// The user agent Stilebase's own check uses: Stilebase answers it `402` in watch mode too.
pub const AGENT: &str = "StilebaseCheck/1.0";

/// A browser's request, as a person's.
const BROWSER: &[(&str, &str)] = &[
    (
        "user-agent",
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36",
    ),
    (
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    ),
    ("accept-language", "en-US,en;q=0.9"),
    ("accept-encoding", "gzip, deflate, br"),
    ("sec-fetch-dest", "document"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-site", "none"),
    ("upgrade-insecure-requests", "1"),
];

/// How long each request may take.
const LIMIT: Duration = Duration::from_secs(20);

/// One line of the check's report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub ok: bool,
    pub text: String,
}

fn ok(text: impl Into<String>) -> Finding {
    Finding {
        ok: true,
        text: text.into(),
    }
}

fn fail(text: impl Into<String>) -> Finding {
    Finding {
        ok: false,
        text: text.into(),
    }
}

/// The command: 0 when every finding is ok, 1 otherwise, 2 for a wrong use.
pub fn cli(args: &[String]) -> i32 {
    let url = match args {
        [] => None,
        [one] if one == "--help" || one == "-h" => {
            println!("usage: stilebase-gate check [https://your-site.example/a-priced-page]");
            return 0;
        }
        [one] => match one.parse::<Uri>() {
            Ok(uri)
                if matches!(uri.scheme_str(), Some("http" | "https")) && uri.host().is_some() =>
            {
                Some(uri)
            }
            _ => {
                eprintln!("stilebase-gate check: {one} isn't an http(s) URL");
                return 2;
            }
        },
        _ => {
            eprintln!("usage: stilebase-gate check [https://your-site.example/a-priced-page]");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("stilebase-gate check: {error}");
            return 2;
        }
    };
    let disabled = crate::config::Config::from(|name| std::env::var(name).ok())
        .is_ok_and(|config| config.disabled);
    let mut findings = if disabled {
        // its key, Stilebase and the connection are never tried: naming them would send the owner after the wrong thing
        vec![fail(
            "STILEBASE_DISABLED is set: the gate passes every request without asking Stilebase; remove it to gate",
        )]
    } else {
        here(crate::health::checks_address())
    };
    findings.push(runtime.block_on(upstream_here()));
    if let Some(url) = url {
        findings.extend(runtime.block_on(visitors(&url)));
    }
    for finding in &findings {
        println!(
            "{} {}",
            if finding.ok { "ok:  " } else { "fail:" },
            finding.text
        );
    }
    let failed = findings.iter().filter(|f| !f.ok).count();
    if failed == 0 {
        println!("every check passed");
        0
    } else {
        println!("{failed} check(s) failed");
        1
    }
}

/// The gate's own state, read from its health checks at `address` (None: switched off).
pub fn here(address: Option<SocketAddr>) -> Vec<Finding> {
    let Some(address) = address else {
        return vec![fail(
            "the gate's health checks are off (STILEBASE_HEALTH_PORT=off): its state can't be read here",
        )];
    };
    let Some((status, body)) = local_get(address, "/healthz") else {
        return vec![fail(format!(
            "can't reach the gate's health checks at {address}: run this where the gate runs (docker exec, \
             kubectl exec, or on its server)"
        ))];
    };
    let mut findings = read_health(&body);
    if status != 200 && body["draining"].as_bool() != Some(true) {
        findings.push(fail(
            "the gate's own health check fails (/healthz): it's stalled or its proxy port doesn't answer; a front \
             that checks it (Caddy, a load balancer) sends visitors around the gate. Look at its log, or restart it",
        ));
    }
    findings
}

/// Whether the gate's upstream (its settings here, `STILEBASE_UPSTREAM`) can be reached now, connecting to it
/// directly: the health checks' own upstream check only fails after several attempts, for a site briefly away.
pub async fn upstream_here() -> Finding {
    let config = match crate::config::Config::from(|name| std::env::var(name).ok()) {
        Ok(config) => config,
        Err(problem) => {
            return fail(format!(
                "can't read the gate's settings here ({problem}): run this with the gate's own settings in the \
                 environment (docker exec, kubectl exec; under systemd, with its EnvironmentFile loaded)"
            ))
        }
    };
    let upstream = config.upstream.to_string();
    match crate::health::UpstreamTarget::of(&config).reachable().await {
        Some(true) => ok(format!("your site is reachable from the gate ({upstream})")),
        Some(false) => fail(format!(
            "the gate can't reach your site at {upstream} (STILEBASE_UPSTREAM): check the address, and that \
             your site lets the gate in (its firewall or allow-list); visitors get an error or go around the gate"
        )),
        None => fail("the gate is out of open files: its upstream can't be checked now"),
    }
}

/// Findings from `/healthz`'s body.
pub fn read_health(body: &Value) -> Vec<Finding> {
    let mut findings = vec![];
    let version = body["version"].as_str().unwrap_or("?");
    findings.push(match body["key"].as_str() {
        Some("ok") => ok(format!("stilebase-gate {version}: its key is accepted")),
        Some("missing") => fail(
            "no key: put your key in the file STILEBASE_KEY_FILE names (or STILEBASE_KEY_SECRET_ARN's secret); \
             every request passes until then",
        ),
        Some("enrolling") => fail(
            "the install key is waiting for its site: check STILEBASE_DOMAIN, and approve the site in Stilebase \
             if it asks",
        ),
        Some("refused") => fail(
            "Stilebase refuses the key: put the current key in (a rotated or deleted key stops working)",
        ),
        _ => fail("the health checks' answer has no key state: is this a stilebase-gate?"),
    });
    findings.push(match body["stilebase"].as_str() {
        Some("ok") => ok("Stilebase reached"),
        Some("unknown") => fail("Stilebase not reached yet: wait a minute and run this again"),
        _ => fail(
            "Stilebase can't be reached: the gate needs outbound HTTPS to Stilebase's API (STILEBASE_API_URL); \
             every request passes until it's back",
        ),
    });
    if body["connected"].as_bool() == Some(true) {
        findings.push(ok("connected (Stilebase shows the site as Connected)"));
    } else {
        findings.push(fail(
            "not connected yet: the gate hasn't loaded its site's settings (see the key and Stilebase above)",
        ));
    }
    if body["draining"].as_bool() == Some(true) {
        findings.push(fail(
            "the gate is stopping (draining): run this again on a gate that's serving",
        ));
    }
    findings
}

/// A plain GET to the gate's own health port: its status and JSON body.
fn local_get(address: SocketAddr, path: &str) -> Option<(u16, Value)> {
    let mut stream = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(8))).ok()?;
    let request = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = Vec::new();
    stream.take(1 << 20).read_to_end(&mut answer).ok()?;
    let text = String::from_utf8_lossy(&answer);
    let status = text.get(9..12)?.parse().ok()?;
    let body = text
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str(body.trim()).ok())
        .unwrap_or(Value::Null);
    Some((status, body))
}

type Https = Client<hyper_rustls::HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// An answer: its status and headers.
struct Answer {
    status: u16,
    headers: HeaderMap,
}

async fn get(client: &Https, url: &Uri, headers: &[(&str, &str)]) -> Result<Answer, String> {
    let mut request = Request::get(url.clone());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request
        .body(Empty::new())
        .map_err(|error| error.to_string())?;
    // the status and headers only: the body (a priced page may be a large file) is never read, its connection
    // dropped with it
    let response = tokio::time::timeout(LIMIT, client.request(request))
        .await
        .map_err(|_| format!("no answer within {} s", LIMIT.as_secs()))?
        .map_err(|error| format!("no answer ({error})"))?;
    let (parts, _body) = response.into_parts();
    Ok(Answer {
        status: parts.status.as_u16(),
        headers: parts.headers,
    })
}

/// What visitors get at `url`, as a person and as Stilebase's test agent.
pub async fn visitors(url: &Uri) -> Vec<Finding> {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_secs(10)));
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    let client: Https = Client::builder(TokioExecutor::new()).build(https);
    let mut findings = vec![];

    // a person first: a cache in front would keep their page and give it to the agent after
    match get(&client, url, BROWSER).await {
        Ok(person) if (300..400).contains(&person.status) => {
            findings.push(fail(redirected(url, &person)));
            return findings;
        }
        Ok(person) if (200..300).contains(&person.status) => {
            findings.push(ok(format!("a person gets {url} ({})", person.status)))
        }
        Ok(person) if matches!(person.status, 402 | 403) => findings.push(fail(format!(
            "a person gets {} at {url}: people should get the page (is a browser check on, or this address \
             blocked?)",
            person.status
        ))),
        Ok(person) => findings.push(fail(format!(
            "a person gets {} at {url}: your site, or the way to it, answers an error",
            person.status
        ))),
        Err(error) => {
            findings.push(fail(format!("a person gets nothing at {url}: {error}")));
            return findings;
        }
    }

    // the same accept and encoding as the person: a cache keeping a copy by them (Vary) would answer the agent too
    let agent = agent_headers(&[]);
    let required = match get(&client, url, &agent).await {
        Ok(answer) if answer.status == 402 => match header(&answer.headers, "payment-required") {
            Some(required) => {
                findings.push(ok(format!(
                    "an AI agent is asked to pay at {url} (402), right after a person: no cache in front"
                )));
                Some(required)
            }
            None => {
                findings.push(fail(format!(
                    "an AI agent gets a 402 at {url} without PAYMENT-REQUIRED: something in front answers \
                     instead of the gate"
                )));
                None
            }
        },
        Ok(answer) if (300..400).contains(&answer.status) => {
            findings.push(fail(redirected(url, &answer)));
            None
        }
        Ok(answer) if (200..300).contains(&answer.status) => {
            findings.push(fail(format!(
                "an AI agent gets the page at {url} ({}): {}",
                answer.status,
                why_served(&answer.headers)
            )));
            None
        }
        Ok(answer) => {
            findings.push(fail(format!(
                "an AI agent gets {} at {url}, not the 402: {}",
                answer.status,
                why_served(&answer.headers)
            )));
            None
        }
        Err(error) => {
            findings.push(fail(format!("an AI agent gets nothing at {url}: {error}")));
            None
        }
    };

    if let Some(required) = required {
        match forged_payment(&required, epoch_seconds(), random_nonce()) {
            Some(payment) => {
                let paying = agent_headers(&[("payment-signature", payment.as_str())]);
                findings.push(match get(&client, url, &paying).await {
                    Ok(answer) => judged(&required, &answer, url),
                    Err(error) => fail(format!("a forged payment got nothing at {url}: {error}")),
                });
            }
            None => findings.push(fail(
                "the 402's PAYMENT-REQUIRED can't be read: something in front changes it",
            )),
        }
        for variant in variants(url) {
            // a person first, as for the page: a cache keyed by extension keeps what a person got there
            let _ = get(&client, &variant, BROWSER).await;
            findings.push(match get(&client, &variant, &agent).await {
                Ok(answer) if answer.status == 402 => {
                    ok(format!("an AI agent is asked to pay at {variant} too"))
                }
                Ok(answer) if (200..300).contains(&answer.status) => fail(format!(
                    "an AI agent gets the page at {variant} ({}): a cache or a path rule in front (one by \
                     extension, such as *.css) takes it for another page; fix the rule and purge that address \
                     from the cache: {}",
                    answer.status,
                    why_served(&answer.headers)
                )),
                // a 404 and the like: the site has no such page, which costs nothing
                Ok(answer) => ok(format!("{variant} isn't served ({})", answer.status)),
                Err(error) => fail(format!("an AI agent gets nothing at {variant}: {error}")),
            });
        }
    }
    findings
}

/// Stilebase's test agent with the person's accept and encoding, and `extra`.
fn agent_headers<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut headers: Vec<(&str, &str)> = BROWSER
        .iter()
        .filter(|(name, _)| matches!(*name, "accept" | "accept-encoding" | "accept-language"))
        .copied()
        .collect();
    headers.push(("user-agent", AGENT));
    headers.extend_from_slice(extra);
    headers
}

fn judged(unpaid: &str, answer: &Answer, url: &Uri) -> Finding {
    let required = header(&answer.headers, "payment-required");
    match judge(unpaid, answer.status, required.as_deref()) {
        Ok(text) => ok(text),
        Err(text) => fail(format!("{text} ({url})")),
    }
}

/// What a forged payment's answer says, from its status and `PAYMENT-REQUIRED`: Stilebase judged and refused it (a
/// 402 whose error isn't the unpaid one's, or a 403), or what went wrong. `unpaid` is the unpaid 402's.
pub fn judge(unpaid: &str, status: u16, required: Option<&str>) -> Result<String, String> {
    let error = |header: &str| -> Option<Value> {
        let value: Value = serde_json::from_slice(&base64_decode(header.trim())?).ok()?;
        Some(value["error"].clone())
    };
    match status {
        200..=299 => Err(format!(
            "a forged payment got the page ({status}): payments aren't checked by Stilebase there"
        )),
        402 => match required.and_then(error) {
            Some(refused) if Some(&refused) != error(unpaid).as_ref() => {
                Ok(format!("a forged payment is refused by Stilebase ({refused})"))
            }
            _ => Err(
                "a forged payment got the same 402 as no payment: it never reached the gate; something in front \
                 removes PAYMENT-SIGNATURE (a CDN's header allow-list): agents can't pay"
                    .into(),
            ),
        },
        // Stilebase refuses a payment with its own 402; a 403 here is something else's (a firewall rule on the
        // payment header in front of the gate, say), which would stop real payments too
        403 => Err(
            "a forged payment got 403, not Stilebase's 402: something in front of the gate may refuse payments \
             (a firewall rule on PAYMENT-SIGNATURE): agents may not be able to pay"
                .into(),
        ),
        503 => Err(
            "a forged payment got 503: Stilebase couldn't judge it now; run this again in a minute".into(),
        ),
        _ => Err(format!("a forged payment got {status}, not Stilebase's refusal")),
    }
}

/// A redirect: the check asks one address, never following, so it names where to run it instead.
fn redirected(url: &Uri, answer: &Answer) -> String {
    match header(&answer.headers, "location") {
        Some(location) => format!(
            "{url} redirects ({}) to {location}: run the check on the address your pages are served at",
            answer.status
        ),
        None => format!(
            "{url} answers a redirect ({}) without a Location: run the check on the address your pages are \
             served at",
            answer.status
        ),
    }
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Why an agent might have got a page: a cache's own headers, else the usual causes.
pub fn why_served(headers: &HeaderMap) -> String {
    let cached = header(headers, "x-cache").is_some_and(|v| v.to_ascii_lowercase().contains("hit"))
        || header(headers, "cf-cache-status").is_some_and(|v| v.eq_ignore_ascii_case("hit"))
        || header(headers, "age")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .is_some_and(|age| age > 0);
    if cached {
        "a cache in front answered (its headers say so): turn caching off for your pages, and purge this address \
         from it (this check's own visit may have put the page there)"
            .into()
    } else {
        "the gate isn't in front of this address, a cache answered, or this page is free under your prices \
         (try a page that costs something)"
            .into()
    }
}

/// Spellings of `url` that a cache or a path rule in front could take for another page.
pub fn variants(url: &Uri) -> Vec<Uri> {
    let path = url.path();
    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    let base = |path: &str| -> Option<Uri> {
        let mut parts = url.clone().into_parts();
        parts.path_and_query = format!("{path}{query}").parse().ok();
        Uri::from_parts(parts).ok()
    };
    let mut out = vec![];
    out.extend(base(&format!("{path};x.css")));
    let swapped: String = path
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    if swapped != path {
        out.extend(base(&swapped));
    }
    out
}

/// A well-formed x402 payment for the 402's first requirement whose signature can't be valid: only a gate that has
/// Stilebase check payments keeps the page closed. `required` is the 402's `PAYMENT-REQUIRED` (base64 JSON).
pub fn forged_payment(required: &str, now: u64, nonce: String) -> Option<String> {
    let required: Value = serde_json::from_slice(&base64_decode(required.trim())?).ok()?;
    let accepted = required["accepts"].get(0)?.clone();
    let pay_to = accepted["payTo"].as_str()?.to_string();
    let amount = accepted["amount"]
        .as_str()
        .or_else(|| accepted["maxAmountRequired"].as_str())?
        .to_string();
    let payment = json!({
        "x402Version": required["x402Version"].as_u64().unwrap_or(2),
        "accepted": accepted,
        "payload": {
            "signature": format!("0x{}", "00".repeat(65)),
            "authorization": {
                "from": format!("0x{}", "00".repeat(20)),
                "to": pay_to,
                "value": amount,
                "validAfter": now.saturating_sub(60).to_string(),
                "validBefore": (now + 60).to_string(),
                "nonce": nonce,
            },
        },
    });
    Some(crate::proxy::base64_encode(payment.to_string().as_bytes()))
}

fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn random_nonce() -> String {
    let mut bytes = [0u8; 32];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes);
    format!("0x{}", hex::encode(bytes))
}

/// Standard base64 (padding optional); None for anything else.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for c in text.trim_end_matches('=').bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_healthy_gate_is_all_ok() {
        let body = json!({"status": "ok", "draining": false, "key": "ok", "stilebase": "ok", "connected": true,
            "version": "0.2.0"});
        let findings = read_health(&body);
        assert!(findings.iter().all(|f| f.ok), "{findings:?}");
        assert!(findings[0].text.contains("0.2.0"));
    }

    #[test]
    fn each_problem_says_what_to_do() {
        let body =
            json!({"key": "missing", "stilebase": "failing", "connected": false, "draining": true});
        let findings = read_health(&body);
        let failed: Vec<_> = findings.iter().filter(|f| !f.ok).collect();
        assert_eq!(failed.len(), 4, "{findings:?}");
        assert!(failed[0].text.contains("STILEBASE_KEY_FILE"));
        assert!(failed[1].text.contains("outbound HTTPS"));
        assert!(failed[3].text.contains("stopping"));
        let enrolling = read_health(&json!({"key": "enrolling"}));
        assert!(enrolling[0].text.contains("STILEBASE_DOMAIN"));
    }

    #[test]
    fn a_failing_health_check_is_said_even_when_the_rest_is_fine() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut stream = stream.unwrap();
                let mut buffer = [0u8; 512];
                let _ = stream.read(&mut buffer);
                let body = r#"{"status":"failing","draining":false,"key":"ok","stilebase":"ok","connected":true}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let findings = here(Some(address));
        assert!(
            findings
                .iter()
                .any(|f| !f.ok && f.text.contains("own health check fails")),
            "{findings:?}"
        );
    }

    #[test]
    fn no_health_checks_here_is_said() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let findings = here(Some(address));
        assert!(!findings[0].ok && findings[0].text.contains("run this where the gate runs"));
        assert!(here(None)[0].text.contains("STILEBASE_HEALTH_PORT=off"));
    }

    #[test]
    fn variants_are_the_extension_trick_and_the_case_swapped() {
        let url: Uri = "https://shop.example.com/Listings/42?x=1".parse().unwrap();
        let out: Vec<String> = variants(&url).iter().map(Uri::to_string).collect();
        assert_eq!(
            out,
            [
                "https://shop.example.com/Listings/42;x.css?x=1",
                "https://shop.example.com/lISTINGS/42?x=1"
            ]
        );
        // nothing to swap
        assert_eq!(variants(&"https://a.example/42".parse().unwrap()).len(), 1);
    }

    #[test]
    fn the_forged_payment_answers_the_402s_requirement_with_a_signature_that_cant_be_valid() {
        let required = json!({"x402Version": 2, "accepts": [{"scheme": "exact", "network": "eip155:84532",
            "amount": "10000", "asset": "0xasset", "payTo": "0xpayto", "maxTimeoutSeconds": 60}]});
        let header = crate::proxy::base64_encode(required.to_string().as_bytes());
        let payment = forged_payment(&header, 1_000, "0xn".into()).unwrap();
        let payment: Value = serde_json::from_slice(&base64_decode(&payment).unwrap()).unwrap();
        assert_eq!(payment["x402Version"], 2);
        assert_eq!(payment["accepted"], required["accepts"][0]);
        let authorization = &payment["payload"]["authorization"];
        assert_eq!(authorization["to"], "0xpayto");
        assert_eq!(authorization["value"], "10000");
        assert_eq!(authorization["validAfter"], "940");
        assert_eq!(authorization["validBefore"], "1060");
        assert_eq!(
            payment["payload"]["signature"],
            format!("0x{}", "00".repeat(65))
        );
        assert!(forged_payment("not base64!", 0, String::new()).is_none());
        assert!(forged_payment(&crate::proxy::base64_encode(b"{}"), 0, String::new()).is_none());
    }

    #[test]
    fn a_forged_payment_counts_as_refused_only_when_stilebase_judged_it() {
        let header = |error: &str| {
            crate::proxy::base64_encode(
                json!({"x402Version": 2, "error": error, "accepts": []})
                    .to_string()
                    .as_bytes(),
            )
        };
        let unpaid = header("PAYMENT-SIGNATURE header is required");
        assert!(judge(
            &unpaid,
            402,
            Some(&header("invalid_exact_evm_payload_signature"))
        )
        .is_ok());
        // the same 402 as without a payment: it never got there
        assert!(judge(&unpaid, 402, Some(&unpaid))
            .unwrap_err()
            .contains("removes PAYMENT-SIGNATURE"));
        assert!(judge(&unpaid, 402, None).is_err());
        assert!(judge(&unpaid, 200, None)
            .unwrap_err()
            .contains("got the page"));
        assert!(judge(&unpaid, 503, None)
            .unwrap_err()
            .contains("run this again"));
        assert!(judge(&unpaid, 403, None)
            .unwrap_err()
            .contains("in front of the gate"));
    }

    #[test]
    fn the_agent_asks_with_the_persons_accept_and_encoding() {
        let headers = agent_headers(&[]);
        for (name, value) in BROWSER.iter().filter(|(n, _)| n.starts_with("accept")) {
            assert!(headers.contains(&(*name, *value)), "{name}");
        }
        assert!(headers.contains(&("user-agent", AGENT)));
    }

    #[test]
    fn a_redirect_names_where_to_run_the_check() {
        let mut headers = HeaderMap::new();
        headers.insert("location", "https://www.shop.example/x".parse().unwrap());
        let url: Uri = "http://shop.example/x".parse().unwrap();
        let text = redirected(
            &url,
            &Answer {
                status: 301,
                headers,
            },
        );
        assert!(
            text.contains("https://www.shop.example/x") && text.contains("301"),
            "{text}"
        );
        let none = redirected(
            &url,
            &Answer {
                status: 302,
                headers: HeaderMap::new(),
            },
        );
        assert!(none.contains("without a Location"));
    }

    #[test]
    fn base64_round_trips() {
        for text in [&b""[..], b"a", b"ab", b"abc", b"abcd", &[0xff, 0x00, 0x10]] {
            assert_eq!(
                base64_decode(&crate::proxy::base64_encode(text)).unwrap(),
                text
            );
        }
    }

    #[test]
    fn a_cache_is_named_when_its_headers_say_so() {
        let mut headers = HeaderMap::new();
        headers.insert("x-cache", "Hit from cloudfront".parse().unwrap());
        assert!(why_served(&headers).contains("cache in front answered"));
        let mut headers = HeaderMap::new();
        headers.insert("age", "12".parse().unwrap());
        assert!(why_served(&headers).contains("cache in front answered"));
        assert!(why_served(&HeaderMap::new()).contains("isn't in front"));
    }
}
