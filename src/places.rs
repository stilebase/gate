//! Places: the connections the proxy serves at once (docs/plans/connections.md, section 2).
//!
//! Each connection takes a place before it's accepted; while none is free, new connections wait in the listener's
//! queue. When places run short, connections that never sent a request are told to close, the oldest first: one
//! silent since it was accepted ([`GRACE`]), or one still sending its first request's headers ([`SLOW_HEADERS`]).
//! That's what a connection made to hold the gate full looks like; a proxy's pooled connection, which has sent a
//! request, is never closed here (it could be sending the next one as it's closed). A WebSocket keeps its connection's
//! place; at most half the places may be WebSockets. Places full for long (busy connections: slow readers, long
//! requests) show in the health checks ([`Places::full_for`]).

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

/// The share of places kept free by closing connections that never sent a request: a quarter.
const FREE_SHARE: usize = 4;

/// A connection silent this long since it was accepted may be closed when places run short. A client sends its
/// request as soon as it's connected, so one that waited in the listener's queue has it there when it's accepted.
pub const GRACE: Duration = Duration::from_millis(250);

/// A connection still sending its first request's headers this long after it was accepted may be closed when places
/// run short: a client, or a proxy, sends them at once.
pub const SLOW_HEADERS: Duration = Duration::from_secs(10);

/// How often a wait for a place looks again for connections to close; and the least time between two looks.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

pub struct Places {
    cap: usize,
    base: Instant,
    rooms: Arc<Semaphore>,
    websockets: Arc<Semaphore>,
    open: Mutex<HashMap<u64, Arc<Connection>>>,
    next: AtomicU64,
    /// Connections told to close that haven't yet: they still hold their places.
    closing: AtomicUsize,
    /// When reclaiming last looked, in milliseconds since `base` (0: never).
    looked_at: AtomicU64,
    /// Since when every place has been taken, in milliseconds since `base` plus one (0: not full).
    full_since: AtomicU64,
}

/// One connection's state, as reclaiming sees it.
pub struct Connection {
    busy: AtomicUsize,
    /// A request of its own was ever handled.
    asked: AtomicBool,
    /// A byte of it was ever read.
    received: AtomicBool,
    /// When it was accepted, in milliseconds since the places' `base`.
    accepted_at: AtomicU64,
    closing: AtomicBool,
    close: Notify,
}

impl Connection {
    /// A request of this connection under way until the guard is dropped (when its answer is sent).
    pub fn busy(self: &Arc<Self>) -> Busy {
        self.asked.store(true, Ordering::SeqCst);
        self.busy.fetch_add(1, Ordering::SeqCst);
        Busy(self.clone())
    }

    /// Resolves when the connection is told to close.
    pub async fn told_to_close(&self) {
        let notified = self.close.notified();
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }

    /// When it was accepted, if it may be closed by `now` (milliseconds since the places' `base`): it never sent a
    /// request, none is under way, and it's silent past `grace` or slow past `slow`.
    fn closable(&self, now: u64, grace: Duration, slow: Duration) -> Option<u64> {
        if self.asked.load(Ordering::SeqCst)
            || self.busy.load(Ordering::SeqCst) != 0
            || self.closing.load(Ordering::SeqCst)
        {
            return None;
        }
        let accepted = self.accepted_at.load(Ordering::SeqCst);
        let waited = now.saturating_sub(accepted);
        let limit = if self.received.load(Ordering::SeqCst) {
            slow
        } else {
            grace
        };
        (u128::from(waited) >= limit.as_millis()).then_some(accepted)
    }
}

/// A request under way on its connection.
pub struct Busy(Arc<Connection>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A connection's place: given back when dropped (the connection, or the WebSocket it became, closed).
pub struct Place {
    _room: OwnedSemaphorePermit,
    id: u64,
    pub connection: Arc<Connection>,
    places: Arc<Places>,
}

impl Place {
    /// The connection is accepted now: its time to send a request starts.
    pub fn accepted(&self) {
        self.connection
            .accepted_at
            .store(self.places.now(), Ordering::SeqCst);
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.places
            .open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        if self.connection.closing.load(Ordering::SeqCst) {
            self.places.closing.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// A WebSocket's share of the places, held while it's joined.
pub struct WebSocketShare(#[allow(dead_code)] OwnedSemaphorePermit);

impl Places {
    pub fn new(cap: usize) -> Arc<Places> {
        let cap = cap.clamp(1, Semaphore::MAX_PERMITS);
        Arc::new(Places {
            cap,
            base: Instant::now(),
            rooms: Arc::new(Semaphore::new(cap)),
            websockets: Arc::new(Semaphore::new((cap / 2).max(1))),
            open: Mutex::default(),
            next: AtomicU64::new(0),
            closing: AtomicUsize::new(0),
            looked_at: AtomicU64::new(0),
            full_since: AtomicU64::new(0),
        })
    }

    fn now(&self) -> u64 {
        u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// The most connections served at once.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Places free now.
    pub fn free(&self) -> usize {
        self.rooms.available_permits()
    }

    /// Every place taken.
    pub fn full(&self) -> bool {
        self.free() == 0
    }

    /// How long every place has been taken while a connection waited (None: not full).
    pub fn full_for(&self) -> Option<Duration> {
        match self.full_since.load(Ordering::SeqCst) {
            0 => None,
            since => Some(Duration::from_millis(self.now().saturating_sub(since - 1))),
        }
    }

    fn wanted_free(&self) -> usize {
        (self.cap / FREE_SHARE).max(1)
    }

    /// A place for the next connection: closes connections that never sent a request while places are short, and
    /// waits while none is free.
    pub async fn take(self: &Arc<Self>) -> Place {
        loop {
            self.reclaim_if_short();
            if let Ok(room) = self.rooms.clone().try_acquire_owned() {
                self.full_since.store(0, Ordering::SeqCst);
                return self.place(room);
            }
            let _ = self.full_since.compare_exchange(
                0,
                self.now() + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
            tokio::select! {
                room = self.rooms.clone().acquire_owned() => {
                    self.full_since.store(0, Ordering::SeqCst);
                    return self.place(room.expect("never closed"));
                }
                () = tokio::time::sleep(LOOK_AGAIN) => {}
            }
        }
    }

    /// Closes enough connections that never sent a request to keep a quarter of the places free, counting those
    /// already told; at most every [`LOOK_AGAIN`].
    fn reclaim_if_short(&self) {
        let short = self
            .wanted_free()
            .saturating_sub(self.free() + self.closing.load(Ordering::SeqCst));
        if short == 0 {
            return;
        }
        let now = self.now();
        let last = self.looked_at.load(Ordering::SeqCst);
        if last != 0 && u128::from(now.saturating_sub(last)) < LOOK_AGAIN.as_millis() {
            return;
        }
        self.looked_at.store(now.max(1), Ordering::SeqCst);
        self.reclaim(short);
    }

    fn place(self: &Arc<Self>, room: OwnedSemaphorePermit) -> Place {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let connection = Arc::new(Connection {
            busy: AtomicUsize::new(0),
            asked: AtomicBool::new(false),
            received: AtomicBool::new(false),
            accepted_at: AtomicU64::new(self.now()),
            closing: AtomicBool::new(false),
            close: Notify::new(),
        });
        self.open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, connection.clone());
        Place {
            _room: room,
            id,
            connection,
            places: self.clone(),
        }
    }

    /// Tells up to `wanted` connections that never sent a request to close, the oldest first; answers how many.
    pub fn reclaim(&self, wanted: usize) -> usize {
        self.reclaim_after(wanted, GRACE, SLOW_HEADERS)
    }

    fn reclaim_after(&self, wanted: usize, grace: Duration, slow: Duration) -> usize {
        if wanted == 0 {
            return 0;
        }
        let now = self.now();
        let mut closable: Vec<(u64, Arc<Connection>)> = {
            let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            open.values()
                .filter_map(|c| c.closable(now, grace, slow).map(|at| (at, c.clone())))
                .collect()
        };
        if closable.len() > wanted {
            closable.select_nth_unstable_by_key(wanted - 1, |(at, _)| *at);
            closable.truncate(wanted);
        }
        for (_, connection) in &closable {
            if !connection.closing.swap(true, Ordering::SeqCst) {
                self.closing.fetch_add(1, Ordering::SeqCst);
                connection.close.notify_waiters();
            }
        }
        closable.len()
    }

    /// A WebSocket's share, or None when half the places are WebSockets already.
    pub fn websocket(&self) -> Option<WebSocketShare> {
        self.websockets
            .clone()
            .try_acquire_owned()
            .ok()
            .map(WebSocketShare)
    }
}

/// A connection's stream, noting its first byte read: a connection that sent something isn't silent.
pub struct Noted<S> {
    inner: S,
    connection: Arc<Connection>,
}

impl<S> Noted<S> {
    pub fn new(inner: S, connection: Arc<Connection>) -> Noted<S> {
        Noted { inner, connection }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Noted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.connection.received.store(true, Ordering::Relaxed);
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Noted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

/// An answer's body that keeps its request busy until it's sent (or dropped).
pub struct Answering<B> {
    inner: B,
    _busy: Busy,
}

impl<B> Answering<B> {
    pub fn new(inner: B, busy: Busy) -> Answering<B> {
        Answering { inner, _busy: busy }
    }
}

impl<B: HttpBody<Data = Bytes> + Unpin> HttpBody for Answering<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Duration = Duration::ZERO;

    fn closing(place: &Place) -> bool {
        place.connection.closing.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn silent_connections_are_closed_oldest_first_never_ones_that_asked() {
        let places = Places::new(8);
        let first = places.take().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = places.take().await;
        let third = places.take().await;
        drop(third.connection.busy()); // it asked once: a pooled connection, never closed here
        let fourth = places.take().await;
        let _working = fourth.connection.busy();
        assert_eq!(places.reclaim_after(1, NONE, NONE), 1);
        assert!(closing(&first) && !closing(&second));
        assert_eq!(places.reclaim_after(5, NONE, NONE), 1);
        assert!(closing(&second) && !closing(&third) && !closing(&fourth));
        assert_eq!(places.closing.load(Ordering::SeqCst), 2);
        drop(first);
        assert_eq!(places.closing.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_connection_sending_its_headers_gets_longer_than_a_silent_one() {
        let places = Places::new(4);
        let sending = places.take().await;
        sending.connection.received.store(true, Ordering::SeqCst);
        let silent = places.take().await;
        assert_eq!(places.reclaim_after(5, NONE, Duration::from_secs(60)), 1);
        assert!(closing(&silent) && !closing(&sending));
        assert_eq!(places.reclaim_after(5, NONE, NONE), 1);
        assert!(closing(&sending));
    }

    #[tokio::test]
    async fn a_connection_just_accepted_is_never_closed() {
        let places = Places::new(2);
        let place = places.take().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        place.accepted(); // accepted only now: its time starts again
        assert_eq!(
            places.reclaim_after(1, Duration::from_millis(20), SLOW_HEADERS),
            0
        );
        assert_eq!(places.reclaim(1), 0);
    }

    #[tokio::test]
    async fn taking_the_last_places_closes_silent_ones_and_waits_for_them() {
        let places = Places::new(2);
        let idle = places.take().await;
        let busy_place = places.take().await;
        let _working = busy_place.connection.busy();
        let waiting = {
            let places = places.clone();
            tokio::spawn(async move { places.take().await })
        };
        tokio::time::timeout(Duration::from_secs(3), idle.connection.told_to_close())
            .await
            .expect("the silent one told to close");
        assert!(!waiting.is_finished());
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(places.full_for().is_some());
        drop(idle); // it closes
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a place once it closed")
            .unwrap();
        assert!(places.full_for().is_none());
    }

    #[tokio::test]
    async fn those_told_already_count_towards_the_places_freed() {
        let places = Places::new(10);
        let mut held = Vec::new();
        for _ in 0..10 {
            held.push(places.take().await);
        }
        tokio::time::sleep(GRACE + Duration::from_millis(50)).await;
        places.reclaim_if_short();
        assert_eq!(places.closing.load(Ordering::SeqCst), 2); // a quarter of 10
        tokio::time::sleep(LOOK_AGAIN + Duration::from_millis(10)).await;
        places.reclaim_if_short(); // those told still closing: nobody else told
        assert_eq!(places.closing.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn at_most_half_the_places_are_websockets() {
        let places = Places::new(4);
        let a = places.websocket();
        let b = places.websocket();
        assert!(a.is_some() && b.is_some());
        assert!(places.websocket().is_none());
        drop(a);
        assert!(places.websocket().is_some());
        assert!(Places::new(1).websocket().is_some());
    }

    #[tokio::test]
    async fn a_place_given_back_leaves_the_list() {
        let places = Places::new(2);
        let place = places.take().await;
        drop(place);
        assert_eq!(places.reclaim_after(5, NONE, NONE), 0);
        assert_eq!(places.free(), 2);
    }
}
