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
use crate::install::{
    failed_retry_seconds, listed_domain, new_nonce, normalize_host, proof_answer,
    read_enroll_answer, site_for, EnrollSite, InstallKey, Key,
};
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

/// A paid answer to hold, then settle (section 7), with the site that decided it.
pub struct Hold {
    site: Arc<Site>,
    body: Value,
    pub max_bytes: u64,
    settle_timeout: Duration,
}

impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hold")
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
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
    site: &'a Site,
    probe: Option<u64>,
}

impl Drop for Probing<'_> {
    fn drop(&mut self) {
        let Some(id) = self.probe else { return };
        let mut state = self.site.state.lock().unwrap_or_else(|e| e.into_inner());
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
}

/// The key, as the health checks report it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyState {
    Missing,
    Ok,
    /// An install key without a site yet: enrolling, or waiting for the owner's yes.
    Enrolling,
    /// Stilebase answered `401`: the key was rotated or is wrong.
    Refused,
}

/// Stilebase, as the health checks report it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Unknown,
    Ok,
    Failing,
}

/// What `/healthz` says in its body; never what decides its status.
#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub key: KeyState,
    pub stilebase: Reach,
    /// Settings are loaded for a site: the gate is deciding with Stilebase.
    pub connected: bool,
    /// The sites (gateways) the gate holds.
    pub sites: usize,
}

/// Everything the gate keeps for one gateway (SPEC section 11, "Kept per gateway"): the site key it calls with (the
/// newest, after a rotation), the settings, the breaker, remembered passes and decisions in flight. A payment held
/// with a site still settles with it after the gate left it.
pub struct Site {
    gateway_id: String,
    key: Mutex<SiteKey>,
    settings: watch::Receiver<Loaded>,
    state: Mutex<State>,
    started: Instant,
    /// Woken to fetch the settings now (a rotated key's own).
    wake: tokio::sync::Notify,
}

impl Site {
    fn key(&self) -> SiteKey {
        self.key.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Who holds a site: the primary (a site key's own site, or an install key's primary), or a listed domain
/// (`STILEBASE_DOMAIN`, `STILEBASE_DOMAINS`), with when to enroll it again and the refusals followed for it.
#[derive(Default)]
struct Slot {
    /// The primary's host once named; a listed domain.
    host: Option<String>,
    site: Option<SiteKey>,
    /// When to enroll its host again; None: due.
    ask_at: Option<Instant>,
    /// The site key a refusal (`401`, `404`) last enrolled again for: once each.
    refused_for: Option<SiteKey>,
    /// Refusals followed, counted: one during an enroll call wins over that call's retry.
    refusals: u64,
    /// A refusal followed, not yet answered by a readable enroll answer begun after it.
    unanswered: bool,
}

impl Slot {
    fn due(&self, now: Instant) -> bool {
        self.ask_at.is_none_or(|at| at <= now)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotId {
    Primary,
    Listed(usize),
}

/// A host seen while the key has no primary: when to ask about it again, and how often it was seen.
#[derive(Clone, Copy)]
struct Seen {
    due: Option<Instant>,
    seen: u64,
}

/// Hosts counted while there's no primary, and dropped hosts' waits kept.
const MAX_HOSTS: usize = 8;
const MAX_DROPPED: usize = 64;
/// At most one enroll call this often.
const ENROLL_EVERY: Duration = Duration::from_secs(10);
/// An enroll call older than this no longer holds the next one back.
const ENROLL_STUCK: Duration = Duration::from_millis(3_500);

/// The key the gate holds and what it holds with it. A new key starts a new holding (`generation`), and an enroll
/// call's answer applies only to the holding that made it.
#[derive(Default)]
struct Holding {
    generation: u64,
    key: Option<Key>,
    install: Option<InstallKey>,
    domain: Option<String>,
    /// The listed domains, and their slots in the same order.
    names: Vec<String>,
    listed: Vec<Slot>,
    /// What enroll calls carry: `STILEBASE_DOMAINS` set.
    sent_domains: Option<Vec<String>>,
    primary: Slot,
    lanes: HashMap<String, Arc<Site>>,
    /// After a failed enroll call: no enroll call, for any host, before this.
    next_enroll_at: Option<Instant>,
    /// The last enroll call started, and whether one is out.
    enroll_at: Option<Instant>,
    enrolling: bool,
    /// The process's first enroll call: when it started, and its end.
    first_enroll: Option<(Instant, watch::Receiver<bool>)>,
    /// Hosts seen while there's no primary, least recently seen first.
    hosts: Vec<(String, Seen)>,
    dropped: VecDeque<(String, Option<Instant>)>,
    /// The configured key was refused (a site key's call, or the install key's enroll call, answered `401`).
    refused: bool,
}

impl Holding {
    fn slot(&self, id: SlotId) -> &Slot {
        match id {
            SlotId::Primary => &self.primary,
            SlotId::Listed(i) => &self.listed[i],
        }
    }

    fn slot_mut(&mut self, id: SlotId) -> &mut Slot {
        match id {
            SlotId::Primary => &mut self.primary,
            SlotId::Listed(i) => &mut self.listed[i],
        }
    }

    /// The slots enroll answers fill. With `STILEBASE_DOMAIN` or `STILEBASE_DOMAINS`, never the primary.
    fn slots(&self) -> Vec<SlotId> {
        let listed = (0..self.listed.len()).map(SlotId::Listed);
        if self.domain.is_some() || self.sent_domains.is_some() {
            listed.collect()
        } else {
            std::iter::once(SlotId::Primary).chain(listed).collect()
        }
    }

    fn listed_id(&self, domain: &str) -> Option<SlotId> {
        self.names
            .iter()
            .position(|n| n == domain)
            .map(SlotId::Listed)
    }

    /// The slot deciding requests that aren't to a listed domain: `STILEBASE_DOMAIN`'s own site, else the primary.
    fn fallback(&self) -> SlotId {
        self.domain
            .as_deref()
            .and_then(|d| self.listed_id(d))
            .unwrap_or(SlotId::Primary)
    }

    fn lane_of(&self, id: SlotId) -> Option<Arc<Site>> {
        let slot = match id {
            SlotId::Primary => Some(&self.primary),
            SlotId::Listed(i) => self.listed.get(i),
        };
        let site = slot?.site.as_ref()?;
        self.lanes.get(&site.gateway_id).cloned()
    }

    fn keep_dropped(&mut self, host: &str, due: Option<Instant>) {
        self.dropped.retain(|(h, _)| h != host);
        self.dropped.push_back((host.to_string(), due));
        if self.dropped.len() > MAX_DROPPED {
            self.dropped.pop_front();
        }
    }

    /// Counts a host seen while there's no primary; a ninth drops another (never the one just seen).
    fn see(&mut self, host: &str, now: Instant) {
        let known = match self.hosts.iter().position(|(h, _)| h == host) {
            Some(i) => self.hosts.remove(i).1,
            None => Seen {
                due: self
                    .dropped
                    .iter()
                    .find(|(h, _)| h == host)
                    .and_then(|(_, due)| *due),
                seen: 0,
            },
        };
        self.hosts.push((
            host.to_string(),
            Seen {
                due: known.due,
                seen: known.seen + 1,
            },
        ));
        if self.hosts.len() > MAX_HOSTS {
            // the one seen least often, one already asked about before one due among those, then the least recent
            let mut out = None;
            let mut rank = u64::MAX;
            for (i, (h, seen)) in self.hosts.iter().enumerate() {
                if h == host {
                    continue;
                }
                let due = seen.due.is_none_or(|at| at <= now);
                let r = seen.seen.saturating_mul(2) + u64::from(due);
                if r < rank {
                    (out, rank) = (Some(i), r);
                }
            }
            if let Some(i) = out {
                let (h, seen) = self.hosts.remove(i);
                self.keep_dropped(&h, seen.due);
            }
        }
    }

    /// The host to report: a due one seen most often, the most recently seen of those.
    fn most_seen(&self, now: Instant) -> Option<String> {
        let mut out = None;
        let mut most = 0;
        for (h, seen) in &self.hosts {
            if seen.due.is_none_or(|at| at <= now) && seen.seen >= most {
                (out, most) = (Some(h.clone()), seen.seen);
            }
        }
        out
    }

    /// The host to report now: a refused listed domain, the request's own listed domain without a site, listed
    /// domains without a site, then those with one, then the primary's host or, while there's no primary, the host
    /// seen most.
    fn enroll_target(&self, holder: SlotId, now: Instant) -> Option<String> {
        let listed = || self.listed.iter();
        if let Some(s) = listed().find(|s| s.unanswered && s.due(now)) {
            return s.host.clone();
        }
        let own = self.slot(holder);
        if holder != SlotId::Primary && own.site.is_none() && own.due(now) {
            return own.host.clone();
        }
        if let Some(s) = listed().find(|s| s.site.is_none() && s.due(now)) {
            return s.host.clone();
        }
        if let Some(s) = listed().find(|s| s.site.is_some() && s.due(now)) {
            return s.host.clone();
        }
        if self.domain.is_some() || self.sent_domains.is_some() {
            return None;
        }
        if self.primary.site.is_some() {
            return self.primary.host.clone().filter(|_| self.primary.due(now));
        }
        self.most_seen(now)
    }
}

pub struct Gate {
    config: Config,
    client: Calls,
    holding: Mutex<Holding>,
    reach: Mutex<Reach>,
    warned: Mutex<HashMap<String, Instant>>,
    /// Woken when Stilebase refuses the configured key (`401`): its file or secret is read again at once (`keys.rs`).
    pub refused: tokio::sync::Notify,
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

/// The most calls to Stilebase under way at once, from one gate, by default (`STILEBASE_MAX_CALLS`): a flood of
/// visitors never becomes a flood of connections to Stilebase.
pub const MAX_CALLS: usize = 256;

/// The client for Stilebase, with the turns of the calls under way at once: an eighth (at least one) kept for the
/// settings, enrolling and settling, so they never queue behind a flood of decisions; the rest for decisions.
#[derive(Clone)]
struct Calls {
    client: HttpsClient,
    turns: Arc<tokio::sync::Semaphore>,
    others: Arc<tokio::sync::Semaphore>,
}

impl Calls {
    fn new(max_calls: usize) -> Calls {
        let others = (max_calls / 8).max(1);
        Calls {
            client: https_client(max_calls),
            turns: Arc::new(tokio::sync::Semaphore::new(
                max_calls.saturating_sub(others).max(1),
            )),
            others: Arc::new(tokio::sync::Semaphore::new(others)),
        }
    }
}

fn https_client(max_calls: usize) -> HttpsClient {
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
        .pool_max_idle_per_host(max_calls)
        .pool_timer(TokioTimer::new())
        .build(https)
}

/// A call's outcome: the HTTP status, its `Retry-After`, and the body read as JSON (Null when it isn't), or None
/// when there was no answer.
async fn call_with_headers(
    calls: Calls,
    request: Option<http::Request<Full<Bytes>>>,
) -> Option<(u16, Option<String>, Value)> {
    let request = request?;
    // the calls under way at once, each a connection to Stilebase: past it, a call waits within its caller's time
    // limit (whose expiry is what a slow Stilebase gives)
    let _turn = calls.others.acquire().await.ok()?;
    call_in_turn(calls.client, request).await
}

/// A call that takes no turn (a settle).
async fn call_unqueued(
    calls: Calls,
    request: Option<http::Request<Full<Bytes>>>,
) -> Option<(u16, Value)> {
    call_in_turn(calls.client, request?)
        .await
        .map(|(status, _, value)| (status, value))
}

/// [`call_with_headers`] for a call that has its turn already.
async fn call_in_turn(
    client: HttpsClient,
    request: http::Request<Full<Bytes>>,
) -> Option<(u16, Option<String>, Value)> {
    let answer = client.request(request).await.ok()?;
    let status = answer.status().as_u16();
    let retry_after = answer
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = Limited::new(answer.into_body(), MAX_ANSWER)
        .collect()
        .await
        .ok()?
        .to_bytes();
    Some((
        status,
        retry_after,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
    ))
}

async fn call(calls: Calls, request: Option<http::Request<Full<Bytes>>>) -> Option<(u16, Value)> {
    call_with_headers(calls, request)
        .await
        .map(|(status, _, value)| (status, value))
}

/// The proof's answer (SPEC section 11): never cached, never another's.
fn proof_response(body: String) -> Check {
    Check::Respond(Respond {
        status: 200,
        headers: vec![
            ("content-type".into(), "text/plain; charset=utf-8".into()),
            ("cache-control".into(), "no-store".into()),
        ],
        body: body.into_bytes(),
    })
}

impl Gate {
    /// A gate for `config`, with `STILEBASE_KEY` if it holds one (a key file or secret is followed by `keys.rs`).
    pub fn start(config: Config) -> Arc<Gate> {
        let key = config.key.clone();
        let max_calls = config.max_calls;
        let gate = Arc::new(Gate {
            config,
            client: Calls::new(max_calls),
            holding: Mutex::default(),
            reach: Mutex::new(Reach::Unknown),
            warned: Mutex::default(),
            refused: tokio::sync::Notify::new(),
        });
        if gate.config.disabled {
            tracing::info!("STILEBASE_DISABLED: every request passes, nothing is asked");
            return gate;
        }
        if let Some(problem) = gate.config.key_problem {
            gate.report(problem);
        }
        if key.is_some() {
            gate.set_key(key);
        }
        gate
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn holding(&self) -> std::sync::MutexGuard<'_, Holding> {
        self.holding.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs with `key` from now on, None letting every request pass. A site key for the gateway already held (a
    /// rotation) keeps its settings and state until the new key's settings arrive; an install key with the same id
    /// keeps the sites it found. Whether anything changed.
    pub fn set_key(self: &Arc<Self>, key: Option<Key>) -> bool {
        if self.config.disabled {
            return false;
        }
        let mut h = self.holding();
        if h.key == key {
            return false;
        }
        match key {
            None => {
                let generation = h.generation + 1;
                *h = Holding {
                    generation,
                    ..Holding::default()
                };
            }
            Some(Key::Site(site)) => {
                let same = h.install.is_none()
                    && h.primary
                        .site
                        .as_ref()
                        .is_some_and(|s| s.gateway_id == site.gateway_id);
                if !same {
                    let generation = h.generation + 1;
                    *h = Holding {
                        generation,
                        ..Holding::default()
                    };
                    if self.config.domains.is_some() {
                        self.report("STILEBASE_DOMAINS needs an install key (sbi_…): every request is decided with this site key's site");
                    }
                }
                h.key = Some(Key::Site(site.clone()));
                h.refused = false;
                self.hold(&mut h, SlotId::Primary, Some(site));
            }
            Some(Key::Install(install)) => {
                let same = h
                    .install
                    .as_ref()
                    .is_some_and(|i| i.key_id == install.key_id);
                if same {
                    // a new secret for the same key: the sites it found stay, and it may enroll again at once; an
                    // enroll call out with the old secret no longer counts (a late 401 for it says nothing of this one)
                    h.generation += 1;
                    h.enrolling = false;
                    h.enroll_at = None;
                    h.next_enroll_at = None;
                    h.primary.ask_at = None;
                    for slot in &mut h.listed {
                        slot.ask_at = None;
                    }
                    // and the hosts seen: a wait the old secret's refusal set says nothing of the new one
                    for (_, seen) in &mut h.hosts {
                        seen.due = None;
                    }
                    for (_, due) in &mut h.dropped {
                        *due = None;
                    }
                } else {
                    let generation = h.generation + 1;
                    *h = self.install_holding(generation);
                }
                h.key = Some(Key::Install(install.clone()));
                h.install = Some(install);
                h.refused = false;
            }
        }
        true
    }

    /// A fresh holding for an install key: its listed domains from the configuration (warnings said once).
    fn install_holding(&self, generation: u64) -> Holding {
        let config = &self.config;
        if config.domain_ignored {
            self.report("STILEBASE_DOMAIN isn't a bare domain (like example.com): each request's host is reported instead");
        }
        let mut names: Vec<String> = config.domain.iter().cloned().collect();
        let mut sent_domains = None;
        if let Some((domains, ignored)) = &config.domains {
            if *ignored > 0 {
                self.report(&format!("STILEBASE_DOMAINS: {ignored} entries ignored (not bare domains like example.com, or past the 50th)"));
            }
            names = domains.clone();
            sent_domains = Some(domains.clone());
        }
        let listed = names
            .iter()
            .map(|name| Slot {
                host: Some(name.clone()),
                ..Slot::default()
            })
            .collect();
        Holding {
            generation,
            domain: config.domain.clone(),
            names,
            listed,
            sent_domains,
            ..Holding::default()
        }
    }

    /// Sets a slot's site: its gateway's lane made if new, given the newest key (every slot on it follows), and the
    /// lane of a gateway no slot names any more dropped (a decision of it in flight then decides its own request only).
    fn hold(self: &Arc<Self>, h: &mut Holding, id: SlotId, site: Option<SiteKey>) {
        let old = std::mem::replace(&mut h.slot_mut(id).site, site.clone());
        let old_gateway = old.as_ref().map(|s| s.gateway_id.clone());
        if old_gateway != site.as_ref().map(|s| s.gateway_id.clone()) {
            h.slot_mut(id).refused_for = None;
        }
        if let Some(site) = &site {
            match h.lanes.get(&site.gateway_id) {
                None => {
                    let lane = self.new_site(site.clone(), None);
                    h.lanes.insert(site.gateway_id.clone(), lane);
                }
                Some(lane) => {
                    let mut key = lane.key.lock().unwrap_or_else(|e| e.into_inner());
                    if *key != *site {
                        *key = site.clone();
                        drop(key);
                        // the old key's refusals opened the breaker, if anything did: the new key starts it closed
                        lane.state.lock().unwrap_or_else(|e| e.into_inner()).breaker =
                            Breaker::default();
                        lane.wake.notify_one();
                    }
                }
            }
            for other in h.slots().into_iter().chain([SlotId::Primary]) {
                let slot = h.slot_mut(other);
                if slot
                    .site
                    .as_ref()
                    .is_some_and(|s| s.gateway_id == site.gateway_id && s != site)
                {
                    slot.site = Some(site.clone());
                }
            }
        }
        if let Some(gone) = old_gateway {
            let named = h.slots().into_iter().chain([SlotId::Primary]).any(|other| {
                h.slot(other)
                    .site
                    .as_ref()
                    .is_some_and(|s| s.gateway_id == gone)
            });
            if !named {
                h.lanes.remove(&gone);
            }
        }
    }

    /// A lane for `key`'s gateway, its settings fetched in the background (`kept`: settings to start from).
    fn new_site(self: &Arc<Self>, key: SiteKey, kept: Option<Arc<Settings>>) -> Arc<Site> {
        let loaded = kept.map_or_else(Loaded::default, |settings| Loaded {
            tried: true,
            settings: Some(settings),
        });
        let (sender, settings) = watch::channel(loaded);
        let site = Arc::new(Site {
            gateway_id: key.gateway_id.clone(),
            key: Mutex::new(key),
            settings,
            state: Mutex::default(),
            started: Instant::now(),
            wake: tokio::sync::Notify::new(),
        });
        tokio::spawn(Gate::refresh(
            Arc::downgrade(self),
            Arc::downgrade(&site),
            sender,
        ));
        site
    }

    pub fn status(&self) -> Status {
        let h = self.holding();
        let connected = h
            .lanes
            .values()
            .any(|site| site.settings.borrow().settings.is_some());
        let key = match (&h.key, h.refused) {
            (None, _) => KeyState::Missing,
            (Some(_), true) => KeyState::Refused,
            (Some(Key::Install(_)), false) if h.lanes.is_empty() => KeyState::Enrolling,
            (Some(_), false) => KeyState::Ok,
        };
        let sites = h.lanes.len();
        drop(h);
        Status {
            key,
            stilebase: *self.reach.lock().unwrap_or_else(|e| e.into_inner()),
            connected,
            sites,
        }
    }

    /// Notes how a call to Stilebase signed with `key` went: for the health checks, and a refused or gone site key
    /// followed (SPEC section 11).
    fn heard(self: &Arc<Self>, key: &SiteKey, answer: Option<u16>) {
        *self.reach.lock().unwrap_or_else(|e| e.into_inner()) = if answer.is_some() {
            Reach::Ok
        } else {
            Reach::Failing
        };
        match answer {
            Some(status @ (401 | 404)) => self.site_refused(key, status),
            Some(200) => self.accepted(key),
            _ => {}
        }
    }

    /// A call with a site key was refused (`401`: rotated) or its site is gone (`404`: archived). With a site key of
    /// the gate's own, a `401` has the key read again; with an install key's, each slot holding it enrolls again as
    /// soon as the key may, once for each key held.
    fn site_refused(self: &Arc<Self>, key: &SiteKey, status: u16) {
        let mut h = self.holding();
        if h.install.is_none() {
            if status == 401 && h.primary.site.as_ref() == Some(key) {
                h.refused = true;
                drop(h);
                self.report("Stilebase refused the site key (401): rotated, or wrong");
                self.refused.notify_one();
            }
            return;
        }
        for id in h.slots() {
            let slot = h.slot_mut(id);
            if slot.site.as_ref() != Some(key) || slot.refused_for.as_ref() == Some(key) {
                continue;
            }
            slot.refused_for = Some(key.clone());
            slot.refusals += 1;
            slot.unanswered = true;
            slot.ask_at = None;
        }
    }

    /// A call signed with the site key was answered: a later refusal of it is new, and followed.
    fn accepted(&self, key: &SiteKey) {
        let mut h = self.holding();
        if h.install.is_none() && h.primary.site.as_ref() == Some(key) {
            h.refused = false;
        }
        for id in h.slots() {
            let slot = h.slot_mut(id);
            if slot.refused_for.as_ref() == Some(key) {
                slot.refused_for = None;
            }
        }
    }

    fn holds(&self, site: &Site) -> bool {
        self.holding()
            .lanes
            .get(&site.gateway_id)
            .is_some_and(|s| std::ptr::eq(Arc::as_ptr(s), site))
    }

    /// Reports a problem: a warning, at most once a minute for each message. Never the key.
    pub fn report(&self, message: &str) {
        let now = Instant::now();
        let mut warned = self.warned.lock().unwrap_or_else(|e| e.into_inner());
        if warned.len() > 100 {
            warned.clear();
        }
        match warned.get(message) {
            Some(at) if now.duration_since(*at) < Duration::from_secs(60) => {}
            _ => {
                warned.insert(message.to_string(), now);
                tracing::warn!("{message}");
            }
        }
    }

    fn signed(
        &self,
        secret: &str,
        method: &str,
        path: &str,
        body: Vec<u8>,
        client_header: bool,
    ) -> Option<http::Request<Full<Bytes>>> {
        let mut request = http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.config.api_url))
            .header("content-type", "application/json");
        for (name, value) in signed_headers(secret, epoch_seconds(), method, path, &body) {
            request = request.header(name, value);
        }
        if client_header {
            request = request.header(
                "Stilebase-Client",
                format!("stilebase-gate/{} gate/proxy", crate::VERSION),
            );
        }
        request.body(Full::new(Bytes::from(body))).ok()
    }

    /// Fetches a site's settings, then again every `refresh_seconds` (section 3), while the gate holds the site; at
    /// once when woken (a rotated key).
    async fn refresh(
        gate: std::sync::Weak<Gate>,
        site: std::sync::Weak<Site>,
        sender: watch::Sender<Loaded>,
    ) {
        loop {
            let (Some(g), Some(s)) = (gate.upgrade(), site.upgrade()) else {
                return;
            };
            if !g.holds(&s) {
                return;
            }
            let key = s.key();
            let path = format!("/v1/gate/sites/{}/settings", key.gateway_id);
            let request = g.signed(&key.secret, "GET", &path, vec![], true);
            let answer = tokio::time::timeout(SETTINGS_WAIT, call(g.client.clone(), request))
                .await
                .ok()
                .flatten();
            g.heard(&key, answer.as_ref().map(|(status, _)| *status));
            let current = sender.borrow().settings.clone();
            let settings = match answer {
                Some((200, body)) if body.is_object() => Settings::parse(&body).map(Arc::new),
                Some((404, _)) => {
                    g.report(
                        "Stilebase doesn't know this site key's gateway (404): its requests pass",
                    );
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
            let wait = tokio::time::sleep(Duration::from_secs(every.min(86_400)));
            let woken = s.wake.notified();
            drop(g);
            tokio::select! {
                () = wait => {}
                () = woken => {}
            }
            drop(s);
        }
    }

    /// A site's settings, waiting for the first fetch at most until `deadline`.
    async fn settings_of(site: &Site, deadline: Instant) -> Option<Arc<Settings>> {
        let mut settings = site.settings.clone();
        let _ = tokio::time::timeout_at(deadline.into(), settings.wait_for(|l| l.tried)).await;
        let loaded = settings.borrow().clone();
        loaded.settings
    }

    /// Reports a host when one is due (SPEC section 11): one call at a time, at most one every 10 s. `seen`: the
    /// request's host when the primary decides it (counted while there's no primary); `holder`: the request's slot.
    fn enroll(self: &Arc<Self>, h: &mut Holding, seen: Option<&str>, holder: SlotId, now: Instant) {
        if let Some(host) = seen {
            if h.primary.site.is_none() {
                h.see(host, now);
            }
        }
        if h.next_enroll_at.is_some_and(|at| now < at) {
            return;
        }
        if h.enrolling
            && h.enroll_at
                .is_some_and(|at| now.duration_since(at) < ENROLL_STUCK)
        {
            return;
        }
        if h.enroll_at
            .is_some_and(|at| now.duration_since(at) < ENROLL_EVERY)
        {
            return;
        }
        let Some(target) = h.enroll_target(holder, now) else {
            return;
        };
        let Some(install) = h.install.clone() else {
            return;
        };
        h.enroll_at = Some(now);
        h.enrolling = true;
        let (done, finished) = watch::channel(false);
        if h.first_enroll.is_none() {
            h.first_enroll = Some((now, finished));
        }
        let generation = h.generation;
        let gate = self.clone();
        tokio::spawn(async move {
            gate.enroll_call(install, target, generation).await;
            done.send_replace(true);
        });
    }

    async fn enroll_call(self: &Arc<Self>, install: InstallKey, host: String, generation: u64) {
        // each slot's refusals as the call starts: this call answers a refusal followed (if no newer one comes)
        let (before, own, sent_domains) = {
            let h = self.holding();
            let before: Vec<(SlotId, u64, bool)> = h
                .slots()
                .into_iter()
                .map(|id| (id, h.slot(id).refusals, h.slot(id).unanswered))
                .collect();
            (before, h.listed_id(&host), h.sent_domains.clone())
        };
        let mut body = serde_json::json!({
            "host": host,
            "nonce": new_nonce(),
            // a request's Host is the visitor's: never a first site by its check alone
            "source": if own.is_some() { "domain" } else { "request" },
        });
        if let Some(domains) = sent_domains {
            body["domains"] = Value::from(domains);
        }
        let path = format!("/v1/gate/keys/{}/enroll", install.key_id);
        let request = self.signed(
            &install.secret,
            "POST",
            &path,
            body.to_string().into_bytes(),
            true,
        );
        let answer = tokio::time::timeout(
            SETTINGS_WAIT,
            call_with_headers(self.client.clone(), request),
        )
        .await
        .ok()
        .flatten();
        *self.reach.lock().unwrap_or_else(|e| e.into_inner()) = if answer.is_some() {
            Reach::Ok
        } else {
            Reach::Failing
        };
        let mut failed = true;
        let mut read = None;
        let ask_again = match &answer {
            Some((200, retry_after, value)) => {
                let enrolled = read_enroll_answer(value);
                failed = !enrolled.readable;
                if failed {
                    self.report("Stilebase's answer to the install key's enroll call isn't one this version reads");
                    failed_retry_seconds(200, retry_after.as_deref())
                } else {
                    let seconds = enrolled.ask_again_seconds;
                    read = Some(enrolled);
                    seconds
                }
            }
            Some((status, retry_after, _)) => {
                self.report(&format!(
                    "Stilebase answered the install key's enroll call {status}"
                ));
                failed_retry_seconds(*status, retry_after.as_deref())
            }
            None => {
                self.report("Stilebase's enroll call got no answer");
                failed_retry_seconds(0, None)
            }
        };
        let refused_key = matches!(answer, Some((401, _, _)));
        let mut h = self.holding();
        if h.generation != generation {
            return; // another key since: this answer is about a key the gate no longer holds
        }
        h.enrolling = false;
        if refused_key {
            h.refused = true;
        } else if answer.is_some() {
            h.refused = false;
        }
        if let Some(answer) = &read {
            for &(id, refusals, unanswered) in &before {
                let named: Option<EnrollSite> = if id == SlotId::Primary {
                    answer.primary.clone()
                } else {
                    let slot_host = h.slot(id).host.clone().unwrap_or_default();
                    site_for(&answer.sites, &slot_host).cloned().or_else(|| {
                        (Some(id) == own)
                            .then(|| answer.own.clone())
                            .flatten()
                            .map(|key| EnrollSite {
                                host: slot_host.clone(),
                                key,
                            })
                    })
                };
                let slot = h.slot(id);
                let answers = unanswered
                    && slot.refusals == refusals
                    && (id == SlotId::Primary || Some(id) == own);
                match named {
                    Some(named) => {
                        if slot.site.as_ref() != Some(&named.key) {
                            self.hold(&mut h, id, Some(named.key.clone()));
                        }
                        if id == SlotId::Primary {
                            h.primary.host = Some(named.host);
                        }
                    }
                    None if answers && slot.site.is_some() => {
                        self.hold(&mut h, id, None);
                        let slot = h.slot_mut(id);
                        slot.refused_for = None;
                        slot.ask_at = None;
                        if id == SlotId::Primary {
                            slot.host = None;
                        }
                    }
                    None => {}
                }
                if answers {
                    h.slot_mut(id).unanswered = false;
                }
            }
        }
        let now = Instant::now();
        let at = now + Duration::from_secs(ask_again);
        if failed {
            h.next_enroll_at = Some(at);
        }
        if let Some((_, seen)) = h.hosts.iter_mut().find(|(known, _)| *known == host) {
            seen.due = Some(at);
        } else if own.is_none() && h.domain.is_none() && h.primary.site.is_none() {
            h.keep_dropped(&host, Some(at));
        }
        for &(id, refusals, _) in &before {
            let slot = h.slot(id);
            // a refusal followed while this call was out wins over its retry: asked again
            if slot.refusals != refusals {
                continue;
            }
            let named = slot.site.is_some() && !slot.unanswered && slot.due(now);
            let primary_own = id == SlotId::Primary
                && slot.site.is_some()
                && slot.host.as_deref() == Some(host.as_str());
            if Some(id) == own || named || primary_own {
                h.slot_mut(id).ask_at = Some(at);
            }
        }
        drop(h);
        if refused_key {
            self.report("Stilebase refused the install key (401): rotated, or wrong");
            self.refused.notify_one();
        }
    }

    /// What to do with this request (sections 6 and 11).
    pub async fn check(self: &Arc<Self>, request: &GateRequest) -> Check {
        if self.config.disabled {
            return PASS;
        }
        // which site decides it, and the host reported with an install key
        let (holder, host, first, generation) = {
            let mut h = self.holding();
            let generation = h.generation;
            match &h.key {
                None => return PASS,
                Some(Key::Site(_)) => (SlotId::Primary, None, None, generation),
                Some(Key::Install(install)) => {
                    let secret = install.secret.clone();
                    let given = normalize_host(request.host.as_deref().unwrap_or_default());
                    let listed = if h.names.is_empty() {
                        None
                    } else {
                        listed_domain(&given, &h.names)
                    };
                    let holder = listed
                        .as_deref()
                        .and_then(|d| h.listed_id(d))
                        .unwrap_or_else(|| h.fallback());
                    // several sites, no STILEBASE_DOMAIN: a host not listed passes, never reported nor proved
                    if holder == SlotId::Primary && h.sent_domains.is_some() {
                        return PASS;
                    }
                    let host = listed.or_else(|| h.domain.clone()).unwrap_or(given);
                    if let Some(proof) =
                        proof_answer(&secret, &host, &request.method, &request.path)
                    {
                        return proof_response(proof);
                    }
                    let seen = (holder == SlotId::Primary).then_some(host.as_str());
                    self.enroll(&mut h, seen, holder, Instant::now());
                    let first = h
                        .first_enroll
                        .clone()
                        .filter(|_| h.slot(holder).site.is_none());
                    (holder, Some(host), first, generation)
                }
            }
        };
        // a cold start waits for its first enroll call and then the settings, within 3 s in all
        let mut deadline = None;
        if let Some((at, mut finished)) = first {
            let until = at + SETTINGS_WAIT;
            if Instant::now() < until {
                let _ =
                    tokio::time::timeout_at(until.into(), finished.wait_for(|done| *done)).await;
                deadline = Some(until);
            }
        }
        // the key changed while this request waited: it passes rather than be decided by another key's site
        let site = {
            let h = self.holding();
            if h.generation != generation {
                return PASS;
            }
            h.lane_of(holder)
        };
        let Some(site) = site else {
            return PASS;
        };
        let deadline = deadline.unwrap_or(site.started + SETTINGS_WAIT);
        let Some(settings) = Gate::settings_of(&site, deadline).await else {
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
        // a remembered answer is one visitor's: without their address, one person's pass would be everyone's
        let rememberable = parse_ip(request.ip.as_deref()).is_some()
            || !settings.remember_by.iter().any(|n| n == "client_ip");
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
            let mut state = site.state.lock().unwrap_or_else(|e| e.into_inner());
            if !paying && rememberable && state.remembered.get(&key, now) {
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

        let mut body = decide_body(request, &settings, self.config.assume_https);
        if let (Some(host), Some(object)) = (
            &host,
            body.get_mut("request").and_then(Value::as_object_mut),
        ) {
            object.insert("host".into(), Value::from(host.clone()));
        }
        if let Some(mut shared) = waiting {
            // Another request like this one is being asked about: its answer is ours (never remembered here).
            let answer =
                tokio::time::timeout(budget, shared.answer.wait_for(Option::is_some)).await;
            let answer = match answer {
                Ok(Ok(a)) => a.clone().unwrap_or(UNUSABLE),
                _ => UNUSABLE,
            };
            return self.obey(answer, &site, &settings, body, paying);
        }

        let mut probing = Probing { site: &site, probe };
        let signing_key = site.key();
        let path = format!("/v1/gate/sites/{}/decide", signing_key.gateway_id);
        let call_request = self.signed(
            &signing_key.secret,
            "POST",
            &path,
            body.to_string().into_bytes(),
            false,
        );
        // a turn among the calls under way, within half the budget: none, and the request is decided as when
        // Stilebase can't be reached, though nothing was sent and nothing counts against Stilebase (the breaker, its
        // reach): waiting here is the gate's own queue
        let asked_at = Instant::now();
        let Ok(Ok(turn)) =
            tokio::time::timeout(budget / 2, self.client.turns.clone().acquire_owned()).await
        else {
            {
                let mut state = site.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(id) = probing.probe.take() {
                    if state.breaker.probe.map(|(p, _)| p) == Some(id) {
                        state.breaker.probe = None;
                    }
                }
                if publish.is_some() {
                    state.asking.remove(&shared_key);
                }
            }
            if let Some(sender) = publish {
                sender.send_replace(Some(UNUSABLE));
            }
            self.report("too many calls to Stilebase at once: the request was decided as if it couldn't be reached");
            return self.obey(UNUSABLE, &site, &settings, body, paying);
        };
        let left = budget.saturating_sub(asked_at.elapsed());
        let self_client = self.client.client.clone();
        let running = tokio::spawn(async move {
            let _turn = turn;
            match call_request {
                Some(request) => {
                    tokio::time::timeout(BACKGROUND.max(budget), call_in_turn(self_client, request))
                        .await
                        .ok()
                        .flatten()
                        .map(|(status, _, value)| (status, value))
                }
                None => None,
            }
        });
        // the wait for a turn shortened the call's time: missing that shortened time is the gate's own queue, never
        // counted against Stilebase (its reach, the breaker)
        let shortened = left + Duration::from_millis(5) < budget;
        let mut queued_miss = false;
        let answer = match tokio::time::timeout(left, running).await {
            Ok(Ok(Some((status, value)))) => {
                self.heard(&signing_key, Some(status));
                read_answer(status, &value)
            }
            _ if shortened => {
                queued_miss = true;
                UNUSABLE
            }
            _ => {
                self.heard(&signing_key, None);
                UNUSABLE
            }
        };
        // an answer for a site the gate has since left decides its own request only: never counted, never remembered
        let current = self.holds(&site);
        {
            let mut state = site.state.lock().unwrap_or_else(|e| e.into_inner());
            let probe = probing.probe.take();
            if current && !queued_miss {
                state
                    .breaker
                    .record(answer.usable, Instant::now(), probe, &settings);
            } else if let Some(id) = probe {
                if state.breaker.probe.map(|(p, _)| p) == Some(id) {
                    state.breaker.probe = None;
                }
            }
            if publish.is_some() {
                state.asking.remove(&shared_key);
            }
            // only a plain pass is remembered: one with headers to add or an answer to hold is asked about each time
            let plain = matches!(&answer.decision, Decision::Pass { response_headers, hold: None } if response_headers.is_empty());
            if let (Some(seconds), false, true, true, true) = (
                answer.remember_seconds,
                paying,
                plain,
                rememberable,
                current,
            ) {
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
        self.obey(answer, &site, &settings, body, paying)
    }

    fn obey(
        &self,
        answer: Answer,
        site: &Arc<Site>,
        settings: &Settings,
        body: Value,
        paying: bool,
    ) -> Check {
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
                    site: site.clone(),
                    body,
                    max_bytes: max.min(settings.max_bytes),
                    settle_timeout: Duration::from_millis(settings.settle_timeout_ms),
                });
                Check::Pass {
                    response_headers,
                    hold,
                }
            }
        }
    }

    /// Settles a held payment now that the site answered (section 7), with the site that decided it: `Pass` with the
    /// headers to add, or what to send instead.
    pub async fn settle(self: &Arc<Self>, hold: Hold, status: u16, body: &[u8]) -> Check {
        let site = hold.site;
        let mut sent = hold.body;
        if let Some(object) = sent.as_object_mut() {
            object.insert("delivery".into(), delivery(status, body));
        }
        let key = site.key();
        let path = format!("/v1/gate/sites/{}/settle", key.gateway_id);
        let request = self.signed(
            &key.secret,
            "POST",
            &path,
            sent.to_string().into_bytes(),
            false,
        );
        let answer =
            // never queued for a turn: a settle is a payment already made, and paid requests are bounded by the hold
            // budget
            match tokio::time::timeout(hold.settle_timeout, call_unqueued(self.client.clone(), request))
                .await
            {
                Ok(Some((status, value))) => {
                    self.heard(&key, Some(status));
                    read_answer(status, &value)
                }
                _ => {
                    self.heard(&key, None);
                    UNUSABLE
                }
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
        let (_sender, settings_rx) = watch::channel(Loaded::default());
        let key =
            crate::signing::parse_site_key(&format!("sbk_{}_{}", "a".repeat(32), "b".repeat(64)))
                .unwrap();
        let site = Site {
            gateway_id: key.gateway_id.clone(),
            key: Mutex::new(key),
            settings: settings_rx,
            state: Mutex::default(),
            started: Instant::now(),
            wake: tokio::sync::Notify::new(),
        };
        let settings = Settings {
            breaker_failures: 1,
            breaker_open_seconds: 1,
            ..Settings::default()
        };
        let now = Instant::now();
        let budget = Duration::from_secs(65);
        let later = now + Duration::from_secs(2);
        site.state
            .lock()
            .unwrap()
            .breaker
            .record(false, now, None, &settings);
        let Admit::Yes { probe: Some(id) } =
            site.state.lock().unwrap().breaker.admit(later, budget)
        else {
            panic!("a probe")
        };
        drop(Probing {
            site: &site,
            probe: Some(id),
        });
        let mut state = site.state.lock().unwrap();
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
