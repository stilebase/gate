//! Places: the connections the proxy serves at once (docs/plans/connections.md, section 2).
//!
//! Each connection takes a place before it's accepted; while none is free, new connections wait in the listener's
//! queue. A connection is idle while no request of its own is under way (none sent yet, keep-alive between
//! requests). When places run short, the longest-idle connections are told to close, oldest first, so connections
//! that do nothing can't hold the gate full; a request under way is never closed. A WebSocket keeps its connection's
//! place and counts as busy; at most half the places may be WebSockets.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

/// The share of places kept free by reclaiming idle connections: a tenth.
const FREE_SHARE: usize = 10;

/// A connection is reclaimed only once it's been idle this long: one just accepted has time to send its request.
pub const GRACE: Duration = Duration::from_secs(1);

/// How often a wait for a place looks again for idle connections to close.
const LOOK_AGAIN: Duration = Duration::from_millis(50);

pub struct Places {
    cap: usize,
    rooms: Arc<Semaphore>,
    websockets: Arc<Semaphore>,
    open: Mutex<HashMap<u64, Arc<Connection>>>,
    next: AtomicU64,
}

/// One connection's state, as reclaiming sees it.
pub struct Connection {
    busy: AtomicUsize,
    idle_since: Mutex<Instant>,
    closing: AtomicBool,
    close: Notify,
}

impl Connection {
    /// A request of this connection under way until the guard is dropped (when its answer is sent).
    pub fn busy(self: &Arc<Self>) -> Busy {
        self.busy.fetch_add(1, Ordering::SeqCst);
        Busy(self.clone())
    }

    /// Resolves when the connection is told to close (it was idle and places ran short).
    pub async fn told_to_close(&self) {
        let notified = self.close.notified();
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }

    /// Idle since when, if idle at least `grace` by `now`.
    fn idle(&self, now: Instant, grace: Duration) -> Option<Instant> {
        if self.busy.load(Ordering::SeqCst) != 0 || self.closing.load(Ordering::SeqCst) {
            return None;
        }
        let since = *self.idle_since.lock().unwrap_or_else(|e| e.into_inner());
        (now.saturating_duration_since(since) >= grace).then_some(since)
    }
}

/// A request under way on its connection.
pub struct Busy(Arc<Connection>);

impl Drop for Busy {
    fn drop(&mut self) {
        *self.0.idle_since.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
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

impl Drop for Place {
    fn drop(&mut self) {
        self.places
            .open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

/// A WebSocket's share of the places, held while it's joined.
pub struct WebSocketShare(#[allow(dead_code)] OwnedSemaphorePermit);

impl Places {
    pub fn new(cap: usize) -> Arc<Places> {
        let cap = cap.clamp(1, Semaphore::MAX_PERMITS);
        Arc::new(Places {
            cap,
            rooms: Arc::new(Semaphore::new(cap)),
            websockets: Arc::new(Semaphore::new((cap / 2).max(1))),
            open: Mutex::default(),
            next: AtomicU64::new(0),
        })
    }

    /// Places free now.
    pub fn free(&self) -> usize {
        self.rooms.available_permits()
    }

    /// Every place taken.
    pub fn full(&self) -> bool {
        self.free() == 0
    }

    fn wanted_free(&self) -> usize {
        (self.cap / FREE_SHARE).max(1)
    }

    /// A place for the next connection: reclaims idle connections while places are short, and waits while every
    /// place is busy.
    pub async fn take(self: &Arc<Self>) -> Place {
        loop {
            let free = self.free();
            if free < self.wanted_free() {
                self.reclaim(self.wanted_free() - free);
            }
            if let Ok(room) = self.rooms.clone().try_acquire_owned() {
                return self.place(room);
            }
            tokio::select! {
                room = self.rooms.clone().acquire_owned() => {
                    return self.place(room.expect("never closed"));
                }
                () = tokio::time::sleep(LOOK_AGAIN) => {}
            }
        }
    }

    fn place(self: &Arc<Self>, room: OwnedSemaphorePermit) -> Place {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let connection = Arc::new(Connection {
            busy: AtomicUsize::new(0),
            idle_since: Mutex::new(Instant::now()),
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

    /// Tells up to `wanted` connections idle past [`GRACE`] to close, the longest idle first; answers how many.
    pub fn reclaim(&self, wanted: usize) -> usize {
        self.reclaim_after(wanted, GRACE)
    }

    fn reclaim_after(&self, wanted: usize, grace: Duration) -> usize {
        let now = Instant::now();
        let chosen: Vec<Arc<Connection>> = {
            let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
            let mut idle: Vec<(Instant, &Arc<Connection>)> = open
                .values()
                .filter_map(|c| c.idle(now, grace).map(|since| (since, c)))
                .collect();
            idle.sort_by_key(|(since, _)| *since);
            idle.into_iter()
                .take(wanted)
                .map(|(_, c)| c.clone())
                .collect()
        };
        for connection in &chosen {
            connection.closing.store(true, Ordering::SeqCst);
            connection.close.notify_waiters();
        }
        chosen.len()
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

    #[tokio::test]
    async fn idle_connections_are_reclaimed_oldest_first_never_busy_ones() {
        let places = Places::new(4);
        let first = places.take().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = places.take().await;
        let third = places.take().await;
        let _working = third.connection.busy();
        assert_eq!(places.reclaim_after(1, Duration::ZERO), 1);
        assert!(first.connection.closing.load(Ordering::SeqCst));
        assert!(!second.connection.closing.load(Ordering::SeqCst));
        // the busy one is never chosen, and one told already isn't told again
        assert_eq!(places.reclaim_after(5, Duration::ZERO), 1);
        assert!(second.connection.closing.load(Ordering::SeqCst));
        assert!(!third.connection.closing.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_connection_idle_again_counts_from_its_last_answer() {
        let places = Places::new(4);
        let early = places.take().await;
        let late = places.take().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        drop(early.connection.busy()); // a request just answered
        assert_eq!(places.reclaim_after(1, Duration::ZERO), 1);
        assert!(late.connection.closing.load(Ordering::SeqCst));
        assert!(!early.connection.closing.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn taking_the_last_places_reclaims_idle_ones_and_waits_for_them() {
        let places = Places::new(2);
        let idle = places.take().await;
        let _busy_place = places.take().await;
        let _working = _busy_place.connection.busy();
        let waiting = {
            let places = places.clone();
            tokio::spawn(async move { places.take().await })
        };
        tokio::time::timeout(Duration::from_secs(3), idle.connection.told_to_close())
            .await
            .expect("the idle one told to close");
        assert!(!waiting.is_finished());
        drop(idle); // it closes
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a place once it closed")
            .unwrap();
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
    async fn a_connection_just_accepted_is_never_reclaimed() {
        let places = Places::new(2);
        let fresh = places.take().await;
        assert_eq!(places.reclaim(1), 0);
        assert!(!fresh.connection.closing.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_place_given_back_leaves_the_list() {
        let places = Places::new(2);
        let place = places.take().await;
        drop(place);
        assert_eq!(places.reclaim_after(5, Duration::ZERO), 0);
        assert_eq!(places.free(), 2);
    }
}
