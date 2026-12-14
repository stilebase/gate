//! Places: the connections the proxy serves at once (docs/plans/connections.md, section 2).
//!
//! Each connection takes a place before it's accepted; while none is free, new connections wait in the listener's
//! queue, so the gate never runs out of memory or files. Connections aren't closed to make room (closing one at the
//! wrong moment loses a request already on its way, which the proxy in front would then send around the gate). A
//! WebSocket keeps its connection's place; at most half the places may be WebSockets. Places full for long show in
//! the health checks ([`Places::full_for`]), so a proxy that checks them routes around a gate held full.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub struct Places {
    cap: usize,
    base: Instant,
    rooms: Arc<Semaphore>,
    websockets: Arc<Semaphore>,
    /// Since when every place has been taken with a connection waiting, in milliseconds since `base` plus one (0:
    /// not full).
    full_since: AtomicU64,
}

/// A connection's place: given back when dropped (the connection, or the WebSocket it became, closed).
pub struct Place(#[allow(dead_code)] OwnedSemaphorePermit);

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

    /// How long connections have waited for a place without a break: since a connection last found one free at once
    /// (None: the last one did). Connections served as places free up, each after a wait, still count as waiting.
    pub fn full_for(&self) -> Option<Duration> {
        match self.full_since.load(Ordering::SeqCst) {
            0 => None,
            since => Some(Duration::from_millis(self.now().saturating_sub(since - 1))),
        }
    }

    /// A place for the next connection, waiting while none is free.
    pub async fn take(self: &Arc<Self>) -> Place {
        if let Ok(room) = self.rooms.clone().try_acquire_owned() {
            self.full_since.store(0, Ordering::SeqCst);
            return Place(room);
        }
        let _ =
            self.full_since
                .compare_exchange(0, self.now() + 1, Ordering::SeqCst, Ordering::SeqCst);
        let room = self
            .rooms
            .clone()
            .acquire_owned()
            .await
            .expect("never closed");
        // still counted as full: only a place found free at once ends it
        Place(room)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_connection_waits_while_every_place_is_taken_and_full_counts_from_then() {
        let places = Places::new(1);
        let first = places.take().await;
        assert!(places.full() && places.full_for().is_none()); // full, but nobody waiting
        let waiting = {
            let places = places.clone();
            tokio::spawn(async move { places.take().await })
        };
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!waiting.is_finished());
        assert!(places
            .full_for()
            .is_some_and(|d| d >= Duration::from_millis(40)));
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a place once one is free")
            .unwrap();
        // served after a wait: still full
        assert!(places.full_for().is_some());
        drop(second);
        let _third = places.take().await; // found free at once: the wait is over
        assert!(places.full_for().is_none());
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
    async fn a_place_given_back_is_free_again() {
        let places = Places::new(2);
        let place = places.take().await;
        assert_eq!(places.free(), 1);
        drop(place);
        assert_eq!(places.free(), 2);
    }
}
