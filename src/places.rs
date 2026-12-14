//! Places: the requests the proxy serves at once, and the connections it keeps (docs/plans/connections.md).
//!
//! A request takes a turn once its headers have arrived and gives it back when its answer has been sent; while none
//! is free it waits. Connections are capped apart, at four times the turns ([`crate::limits::connections_for`]): past
//! them, new connections wait in the listener's queue. An idle kept-alive connection (a proxy's pool) holds no turn,
//! so a proxy's idle connections can never keep its own requests out. A WebSocket keeps its request's turn and its
//! connection while it's open; at most half the turns may be WebSockets. Nothing else changes when the gate is full: a
//! full gate is healthy, and says how full it is (`/metrics`), so an autoscaler adds gates.

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub struct Places {
    cap: usize,
    turns: Arc<Semaphore>,
    connection_cap: usize,
    connections: Arc<Semaphore>,
    websocket_cap: usize,
    websockets: Arc<Semaphore>,
}

/// A connection's place: given back when dropped (the connection, or the WebSocket it became, closed).
pub struct Place(#[allow(dead_code)] OwnedSemaphorePermit);

/// A request's turn: given back when dropped (its answer sent, or the WebSocket it became closed).
pub struct Turn(#[allow(dead_code)] OwnedSemaphorePermit);

/// A WebSocket's share of the turns, held while it's joined.
pub struct WebSocketShare(#[allow(dead_code)] OwnedSemaphorePermit);

impl Places {
    /// `cap` requests at once, with `connections` kept.
    pub fn new(cap: usize, connections: usize) -> Arc<Places> {
        let cap = cap.clamp(1, Semaphore::MAX_PERMITS);
        let connection_cap = connections.clamp(cap, Semaphore::MAX_PERMITS);
        let websocket_cap = (cap / 2).max(1);
        Arc::new(Places {
            cap,
            turns: Arc::new(Semaphore::new(cap)),
            connection_cap,
            connections: Arc::new(Semaphore::new(connection_cap)),
            websocket_cap,
            websockets: Arc::new(Semaphore::new(websocket_cap)),
        })
    }

    /// The most requests served at once.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// The most connections kept.
    pub fn connection_cap(&self) -> usize {
        self.connection_cap
    }

    /// Requests served now, open WebSockets among them.
    pub fn open(&self) -> usize {
        self.cap - self.turns.available_permits()
    }

    /// Connections open now.
    pub fn open_connections(&self) -> usize {
        self.connection_cap - self.connections.available_permits()
    }

    /// Open WebSockets now.
    pub fn open_websockets(&self) -> usize {
        self.websocket_cap - self.websockets.available_permits()
    }

    /// Every turn taken.
    pub fn full(&self) -> bool {
        self.turns.available_permits() == 0
    }

    /// A place for the next connection, waiting while none is free. Cancel-safe: a wait dropped takes nothing.
    pub async fn take(self: &Arc<Self>) -> Place {
        Place(
            self.connections
                .clone()
                .acquire_owned()
                .await
                .expect("never closed"),
        )
    }

    /// A turn for a request, waiting while none is free.
    pub async fn turn(self: &Arc<Self>) -> Turn {
        Turn(
            self.turns
                .clone()
                .acquire_owned()
                .await
                .expect("never closed"),
        )
    }

    /// A WebSocket's share, or None when half the turns are WebSockets already.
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
    use std::time::Duration;

    #[tokio::test]
    async fn a_request_waits_while_every_turn_is_taken() {
        let places = Places::new(1, 2);
        let first = places.turn().await;
        assert!(places.full());
        let waiting = {
            let places = places.clone();
            tokio::spawn(async move { places.turn().await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        drop(first);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("a turn once one is free")
            .unwrap();
    }

    #[tokio::test]
    async fn connections_are_counted_apart_from_turns() {
        let places = Places::new(2, 4);
        let _a = places.take().await;
        let _b = places.take().await;
        let _c = places.take().await;
        assert_eq!((places.open_connections(), places.open()), (3, 0));
        let _turn = places.turn().await;
        assert_eq!(
            (places.open(), places.cap(), places.connection_cap()),
            (1, 2, 4)
        );
        // never fewer connections than turns
        assert_eq!(Places::new(8, 2).connection_cap(), 8);
    }

    #[tokio::test]
    async fn at_most_half_the_turns_are_websockets() {
        let places = Places::new(4, 8);
        let a = places.websocket();
        let b = places.websocket();
        assert!(a.is_some() && b.is_some());
        assert_eq!(places.open_websockets(), 2);
        assert!(places.websocket().is_none());
        drop(a);
        assert!(places.websocket().is_some());
        assert!(Places::new(1, 2).websocket().is_some());
    }
}
