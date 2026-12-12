//! The gate (spec/SPEC.md sections 3, 6 and 7): ask Stilebase about each request, do what it says, let everything
//! through when anything goes wrong. The proxy (`proxy.rs`) carries out its decisions.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use serde_json::Value;
use tokio::sync::watch;

use crate::address::parse_ip;
use crate::config::Config;
use crate::protocol::{
    decide_body, delivery, read_answer, remember_key, skipped, unknown_payment, Answer, Decision,
    GateRequest, Headers, Respond, Settings, UNKNOWN_RETRY, UNUSABLE,
};
use crate::signing::{signed_headers, SiteKey};

/// The first requests wait at most this long, in all, for the settings (section 3).
const SETTINGS_WAIT: Duration = Duration::from_secs(3);
const MIN_REFRESH: u64 = 30;
const RETRY_WITHOUT_SETTINGS: u64 = 30;
/// A call past its budget runs on in the background this long in all (section 6, "The connection outlives the budget").
const BACKGROUND: Duration = Duration::from_secs(5);
/// Idle connections to Stilebase are kept this long.
const KEEP_ALIVE: Duration = Duration::from_secs(50);
/// The most of an answer from Stilebase the gate reads.
const MAX_ANSWER: usize = 1024 * 1024;
const COLLECT_HEADER: &str = "stilebase-collect";

type HttpsClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>;

/// What the proxy does with a request.
#[derive(Debug)]
pub enum Check {
    /// Send it to the site; set `response_headers` on its answer; with `hold`, hold the answer and `settle` it.
    Pass {
        response_headers: Headers,
        hold: Option<Hold>,
    },
    Respond(Respond),
}

/// A paid answer to hold, then settle (section 7).
#[derive(Debug)]
pub struct Hold {
    body: Value,
    pub max_bytes: u64,
}

const PASS: Check = Check::Pass {
    response_headers: Vec::new(),
    hold: None,
};

#[derive(Default)]
struct Breaker {
    failures: u64,
    open_until: Option<Instant>,
    /// The probe while half open: its id and when it's forgotten.
    probe: Option<(u64, Instant)>,
    next_probe: u64,
}

enum Admit {
    No,
    Yes { probe: Option<u64> },
}

impl Breaker {
    fn admit(&mut self, now: Instant, budget: Duration) -> Admit {
        let Some(until) = self.open_until else {
            return Admit::Yes { probe: None };
        };
        if now < until || self.probe.is_some_and(|(_, forget)| now < forget) {
            return Admit::No;
        }
        self.next_probe += 1;
        self.probe = Some((self.next_probe, now + budget + Duration::from_secs(1)));
        Admit::Yes {
            probe: Some(self.next_probe),
        }
    }

    fn record(&mut self, ok: bool, now: Instant, probe: Option<u64>, settings: &Settings) {
        if let Some(id) = probe {
            if self.probe.map(|(p, _)| p) != Some(id) {
                return; // a probe forgotten as stale: a newer one decides
            }
            self.probe = None;
        }
        if ok {
            self.failures = 0;
            self.open_until = None;
            return;
        }
        self.failures += 1;
        if self.failures >= settings.breaker_failures {
            self.open_until =
                Some(now + Duration::from_secs(settings.breaker_open_seconds.min(86_400)));
        }
    }
}

/// Remembered `pass` answers: at most `cache_max_entries`, the oldest going first, each until it expires.
#[derive(Default)]
struct Remembered {
    entries: HashMap<String, (Instant, u64)>,
    order: VecDeque<(String, u64)>,
    generation: u64,
}

impl Remembered {
    fn get(&mut self, key: &str, now: Instant) -> bool {
        match self.entries.get(key) {
            Some((until, _)) if *until > now => true,
            Some(_) => {
                self.entries.remove(key);
                false
            }
            None => false,
        }
    }

    fn put(&mut self, key: String, until: Instant, max: u64) {
        self.generation += 1;
        self.entries.insert(key.clone(), (until, self.generation));
        self.order.push_back((key, self.generation));
        while self.entries.len() as u64 > max.max(1) {
            let Some((old, generation)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&old)
                .is_some_and(|(_, g)| *g == generation)
            {
                self.entries.remove(&old);
            }
        }
        if self.order.len() > 2 * self.entries.len() + 16 {
            // keys put again leave their old places behind: dropped now and then
            let entries = &self.entries;
            self.order.retain(|(k, g)| {
                entries
                    .get(k)
                    .is_some_and(|(_, generation)| generation == g)
            });
        }
    }
}

/// A half-open breaker's probe, freed (counting nothing) when its request is dropped before the answer is recorded:
/// a paid request aborted because its agent left or its budget passed never keeps the breaker shut.
struct Probing<'a> {
    gate: &'a Gate,
    probe: Option<u64>,
}

impl Drop for Probing<'_> {
    fn drop(&mut self) {
        let Some(id) = self.probe else { return };
        let mut state = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.breaker.probe.map(|(p, _)| p) == Some(id) {
            state.breaker.probe = None;
        }
    }
}

#[derive(Clone)]
struct Shared {
    since: Instant,
    answer: watch::Receiver<Option<Answer>>,
}

#[derive(Default)]
struct State {
    breaker: Breaker,
    remembered: Remembered,
    asking: HashMap<String, Shared>,
    warned: HashMap<String, Instant>,
}

pub struct Gate {
    config: Config,
    client: HttpsClient,
    settings: watch::Receiver<Loaded>,
    state: Mutex<State>,
    started: Instant,
}

/// The settings, once a first fetch finished (`tried`), and whether the gate runs on them.
#[derive(Clone, Default)]
struct Loaded {
    tried: bool,
    settings: Option<Arc<Settings>>,
}

fn epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn https_client() -> HttpsClient {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_connect_timeout(Some(Duration::from_secs(10)));
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(KEEP_ALIVE)
        .pool_timer(TokioTimer::new())
        .build(https)
}

/// A call's outcome: the HTTP status and the body read as JSON (Null when it isn't), or None when there was no answer.
async fn call(
    client: HttpsClient,
    request: Option<http::Request<Full<Bytes>>>,
) -> Option<(u16, Value)> {
    let answer = client.request(request?).await.ok()?;
    let status = answer.status().as_u16();
    let body = Limited::new(answer.into_body(), MAX_ANSWER)
        .collect()
        .await
        .ok()?
        .to_bytes();
    Some((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
}

impl Gate {
    /// A gate for `config`; its settings are fetched from now on, in the background.
    pub fn start(config: Config) -> Arc<Gate> {
        let (sender, settings) = watch::channel(Loaded::default());
        let gate = Arc::new(Gate {
            config,
            client: https_client(),
            settings,
            state: Mutex::default(),
            started: Instant::now(),
        });
        if let Some(problem) = gate.config.key_problem.filter(|_| !gate.config.disabled) {
            gate.report(problem);
        }
        if gate.config.key.is_some() && !gate.config.disabled {
            tokio::spawn(Gate::refresh(Arc::downgrade(&gate), sender));
        }
        gate
    }

    /// Reports a problem: a warning, at most once a minute for each message. Never the key.
    pub fn report(&self, message: &str) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.warned.len() > 100 {
            state.warned.clear();
        }
        match state.warned.get(message) {
            Some(at) if now.duration_since(*at) < Duration::from_secs(60) => {}
            _ => {
                state.warned.insert(message.to_string(), now);
                tracing::warn!("{message}");
            }
        }
    }

    fn key(&self) -> &SiteKey {
        self.config.key.as_ref().expect("only asked with a key")
    }

    fn signed(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        settings_call: bool,
    ) -> Option<http::Request<Full<Bytes>>> {
        let mut request = http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.config.api_url))
            .header("content-type", "application/json");
        for (name, value) in
            signed_headers(&self.key().secret, epoch_seconds(), method, path, &body)
        {
            request = request.header(name, value);
        }
        if settings_call {
            request = request.header(
                "Stilebase-Client",
                format!("stilebase-gate/{} gate/proxy", crate::VERSION),
            );
        }
        request.body(Full::new(Bytes::from(body))).ok()
    }

    /// Fetches the settings, then again every `refresh_seconds` (section 3), while the gate lives.
    async fn refresh(gate: std::sync::Weak<Gate>, sender: watch::Sender<Loaded>) {
        loop {
            let Some(g) = gate.upgrade() else { return };
            let path = format!("/v1/gate/sites/{}/settings", g.key().gateway_id);
            let request = g.signed("GET", &path, vec![], true);
            let answer = tokio::time::timeout(SETTINGS_WAIT, call(g.client.clone(), request))
                .await
                .ok()
                .flatten();
            let current = sender.borrow().settings.clone();
            let settings = match answer {
                Some((200, body)) if body.is_object() => Settings::parse(&body).map(Arc::new),
                Some((404, _)) => {
                    g.report("Stilebase doesn't know this site key's gateway (404): every request passes");
                    None
                }
                Some((status, _)) => {
                    g.report(&format!(
                        "Stilebase's settings call answered {status}: the last settings stay"
                    ));
                    current
                }
                None => {
                    g.report("Stilebase's settings call got no answer: the last settings stay");
                    current
                }
            };
            let every = settings.as_ref().map_or(RETRY_WITHOUT_SETTINGS, |s| {
                s.refresh_seconds.max(MIN_REFRESH)
            });
            sender.send_replace(Loaded {
                tried: true,
                settings,
            });
            drop(g);
            tokio::time::sleep(Duration::from_secs(every.min(86_400))).await;
        }
    }

    /// The settings the gate runs on, waiting for the first fetch at most until 3 s after the gate started.
    async fn current_settings(&self) -> Option<Arc<Settings>> {
        let mut settings = self.settings.clone();
        let deadline = self.started + SETTINGS_WAIT;
        let _ = tokio::time::timeout_at(deadline.into(), settings.wait_for(|l| l.tried)).await;
        let loaded = settings.borrow().clone();
        loaded.settings
    }

    /// What to do with this request (section 6).
    pub async fn check(&self, request: &GateRequest) -> Check {
        if self.config.disabled || self.config.key.is_none() {
            return PASS;
        }
        let Some(settings) = self.current_settings().await else {
            return PASS;
        };
        if !settings.enabled {
            return PASS;
        }
        let paying = request.payment().is_some();
        if !paying
            && skipped(
                &request.path,
                &settings.skip_prefixes,
                &settings.skip_extensions,
            )
        {
            return PASS;
        }
        let key = remember_key(request, &settings.remember_by);
        let budget = Duration::from_millis(if paying {
            settings.settle_timeout_ms
        } else {
            settings.timeout_ms
        });
        let method = request.method.to_ascii_uppercase();
        let collector = request.header(COLLECT_HEADER).is_some();
        let alike = !paying
            && !collector
            && parse_ip(request.ip.as_deref()).is_some()
            && (method == "GET" || method == "HEAD");
        let shared_key = format!("{method} {key}");

        let (probe, waiting, publish) = {
            let now = Instant::now();
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !paying && state.remembered.get(&key, now) {
                return PASS;
            }
            let probe = match state.breaker.admit(now, budget) {
                Admit::No => {
                    // open: everyone passes; a payment gets 503 rather than a page whose payment can't be told
                    return if paying {
                        Check::Respond(unknown_payment(UNKNOWN_RETRY))
                    } else {
                        PASS
                    };
                }
                Admit::Yes { probe } => probe,
            };
            let mut waiting = None;
            let mut publish = None;
            if alike && probe.is_none() {
                match state.asking.get(&shared_key) {
                    Some(shared) if now.duration_since(shared.since) <= budget => {
                        waiting = Some(shared.clone())
                    }
                    _ => {
                        let (sender, answer) = watch::channel(None);
                        state
                            .asking
                            .insert(shared_key.clone(), Shared { since: now, answer });
                        publish = Some(sender);
                    }
                }
            }
            (probe, waiting, publish)
        };

        let body = decide_body(request, &settings, self.config.assume_https);
        if let Some(mut shared) = waiting {
            // Another request like this one is being asked about: its answer is ours (never remembered here).
            let answer =
                tokio::time::timeout(budget, shared.answer.wait_for(Option::is_some)).await;
            let answer = match answer {
                Ok(Ok(a)) => a.clone().unwrap_or(UNUSABLE),
                _ => UNUSABLE,
            };
            return self.obey(answer, &settings, body, paying);
        }

        let mut probing = Probing { gate: self, probe };
        let path = format!("/v1/gate/sites/{}/decide", self.key().gateway_id);
        let call_request = self.signed("POST", &path, body.to_string().into_bytes(), false);
        let running = tokio::spawn(tokio::time::timeout(
            BACKGROUND.max(budget),
            call(self.client.clone(), call_request),
        ));
        let answer = match tokio::time::timeout(budget, running).await {
            Ok(Ok(Ok(Some((status, value))))) => read_answer(status, &value),
            _ => UNUSABLE,
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.breaker.record(
                answer.usable,
                Instant::now(),
                probing.probe.take(),
                &settings,
            );
            if publish.is_some() {
                state.asking.remove(&shared_key);
            }
            // only a plain pass is remembered: one with headers to add or an answer to hold is asked about each time
            let plain = matches!(&answer.decision, Decision::Pass { response_headers, hold: None } if response_headers.is_empty());
            if let (Some(seconds), false, true) = (answer.remember_seconds, paying, plain) {
                let until = Instant::now() + Duration::from_secs_f64(seconds.min(86_400.0));
                state.remembered.put(key, until, settings.cache_max_entries);
            }
        }
        if let Some(sender) = publish {
            sender.send_replace(Some(answer.clone()));
        }
        if !answer.usable {
            self.report("Stilebase's decision was unusable or late: the request passed");
        }
        self.obey(answer, &settings, body, paying)
    }

    fn obey(&self, answer: Answer, settings: &Settings, body: Value, paying: bool) -> Check {
        if !answer.usable {
            return if paying {
                Check::Respond(unknown_payment(UNKNOWN_RETRY))
            } else {
                PASS
            };
        }
        match answer.decision {
            Decision::Respond(respond) => Check::Respond(respond),
            Decision::Pass {
                response_headers,
                hold,
            } => {
                let hold = hold.map(|max| Hold {
                    body,
                    max_bytes: max.min(settings.max_bytes),
                });
                Check::Pass {
                    response_headers,
                    hold,
                }
            }
        }
    }

    /// Settles a held payment now that the site answered (section 7): `Pass` with the headers to add, or what to send
    /// instead.
    pub async fn settle(&self, hold: Hold, status: u16, body: &[u8]) -> Check {
        let Some(settings) = self.settings.borrow().settings.clone() else {
            return Check::Respond(unknown_payment(UNKNOWN_RETRY));
        };
        let mut sent = hold.body;
        if let Some(object) = sent.as_object_mut() {
            object.insert("delivery".into(), delivery(status, body));
        }
        let path = format!("/v1/gate/sites/{}/settle", self.key().gateway_id);
        let request = self.signed("POST", &path, sent.to_string().into_bytes(), false);
        let budget = Duration::from_millis(settings.settle_timeout_ms);
        let answer = match tokio::time::timeout(budget, call(self.client.clone(), request)).await {
            Ok(Some((status, value))) => read_answer(status, &value),
            _ => UNUSABLE,
        };
        match answer.decision {
            _ if !answer.usable => {
                self.report("Stilebase's settle answer was unusable or late: 503, the payment's outcome unknown");
                Check::Respond(unknown_payment(UNKNOWN_RETRY))
            }
            Decision::Respond(respond) => Check::Respond(respond),
            Decision::Pass {
                response_headers, ..
            } => Check::Pass {
                response_headers,
                hold: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_breaker_opens_and_lets_one_probe_through() {
        let settings = Settings {
            breaker_failures: 2,
            breaker_open_seconds: 30,
            ..Settings::default()
        };
        let mut breaker = Breaker::default();
        let now = Instant::now();
        let budget = Duration::from_secs(1);
        assert!(matches!(
            breaker.admit(now, budget),
            Admit::Yes { probe: None }
        ));
        breaker.record(false, now, None, &settings);
        breaker.record(false, now, None, &settings);
        assert!(matches!(breaker.admit(now, budget), Admit::No));
        let later = now + Duration::from_secs(31);
        let Admit::Yes { probe: Some(id) } = breaker.admit(later, budget) else {
            panic!("a probe")
        };
        assert!(
            matches!(breaker.admit(later, budget), Admit::No),
            "one probe at a time"
        );
        breaker.record(true, later, Some(id), &settings);
        assert!(matches!(
            breaker.admit(later, budget),
            Admit::Yes { probe: None }
        ));
    }

    #[tokio::test]
    async fn a_probe_dropped_before_its_answer_frees_the_breaker() {
        let gate = Gate::start(
            Config::from(|name| (name == "STILEBASE_UPSTREAM").then(|| "http://app".into()))
                .unwrap(),
        );
        let settings = Settings {
            breaker_failures: 1,
            breaker_open_seconds: 1,
            ..Settings::default()
        };
        let now = Instant::now();
        let budget = Duration::from_secs(65);
        let later = now + Duration::from_secs(2);
        {
            let mut state = gate.state.lock().unwrap();
            state.breaker.record(false, now, None, &settings);
        }
        let Admit::Yes { probe: Some(id) } =
            gate.state.lock().unwrap().breaker.admit(later, budget)
        else {
            panic!("a probe")
        };
        drop(Probing {
            gate: &gate,
            probe: Some(id),
        });
        let mut state = gate.state.lock().unwrap();
        assert!(
            matches!(
                state.breaker.admit(later, budget),
                Admit::Yes { probe: Some(_) }
            ),
            "a new probe at once"
        );
    }

    #[test]
    fn remembered_passes_expire_and_the_oldest_go_first() {
        let mut remembered = Remembered::default();
        let now = Instant::now();
        remembered.put("a".into(), now + Duration::from_secs(10), 2);
        remembered.put("b".into(), now + Duration::from_secs(10), 2);
        remembered.put("c".into(), now + Duration::from_secs(10), 2);
        assert!(!remembered.get("a", now) && remembered.get("b", now) && remembered.get("c", now));
        assert!(!remembered.get("b", now + Duration::from_secs(11)));
    }
}
