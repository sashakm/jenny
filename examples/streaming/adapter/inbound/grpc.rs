//! gRPC in (ADR-021): the board's streams as server-streaming methods of
//! `boards.v1.Boards`, from the same declarations as the SSE routes.
//!
//! - `Watch`: a board's events. `Subscribe.resource` names the board, as the route's
//!   `{id}` does; `last_event_id` set gets a `Reset` first.
//! - `WatchCard`: a live card. `WatchRequest.id` names the card, `since` the version the
//!   client read.
//!
//! Their messages are jenny's (`jenny::grpc::streams`), registered into this package.
//! Each call passes the gate on its method (`/boards.v1.Boards/Watch`), then Cedar's
//! `subscribe`, the limits it shares with the SSE and WebSocket streams, and ends at the
//! credential's expiry (`UNAUTHENTICATED`) or at shutdown (`UNAVAILABLE`).

use std::sync::Arc;

use jenny::grpc::GrpcRoutes;
use jenny::port::EventFeed;

use crate::application::cards::Cards;

use super::streams;

/// The `Boards` service, before it is given the use cases.
pub fn methods(cards: &Cards, feed: Arc<dyn EventFeed>) -> GrpcRoutes<Cards> {
    GrpcRoutes::service("boards.v1.Boards")
        .describe("A board's changes as they happen: the streams the REST routes serve as SSE.")
        .events("Watch", streams::board_events(feed.clone()))
        .live("WatchCard", streams::live_card(cards, feed))
}

/// The service, ready to mount.
pub fn service(cards: Cards, feed: Arc<dyn EventFeed>) -> GrpcRoutes {
    methods(&cards, feed).with_state(cards)
}

/// The `boards.v1` package: the REST messages and jenny's stream messages. The adapter
/// adds the service when it is mounted.
pub fn contract() -> jenny::proto::ProtoContract {
    jenny::grpc::streams::messages(super::rest::contract())
}
