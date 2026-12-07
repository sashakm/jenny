//! What the board streams, declared once: the SSE routes, the WebSocket and the gRPC
//! methods all serve these, from the same feed and with the same filter.

use std::sync::Arc;

use jenny::Context;
use jenny::port::EventFeed;
use jenny::port::outbound::Resource;
use jenny::streams::{EventStream, LiveResource};

use crate::application::cards::{Cards, board_resource, card_resource};
use crate::domain::model::{BoardId, Card, CardId};

/// What a board's stream carries: what a board view needs to redraw. `card.assigned`
/// names a person and is not on it, so it never reaches a client, and `card.updated` is
/// about a card, not a board: a live card follows it.
pub const BOARD_EVENTS: [&str; 2] = ["card.created", "card.moved"];

/// A board's events: those whose resource is the board the request names (the route's
/// `{id}`, or `Subscribe.resource` over gRPC). Opening one asks Cedar's `subscribe` about
/// `Board::"<id>"`.
pub fn board_events(feed: Arc<dyn EventFeed>) -> EventStream {
    EventStream::of(BOARD_EVENTS)
        .for_resource("id", |id: String, _cx: Context| async move {
            Ok::<Resource, _>(board_resource(&BoardId::new(id)?))
        })
        .feed(feed)
}

/// A live card: its `card.updated` patches from the version a client read on. Opening
/// one reads the card through the use case (so a missing card is 404) and asks
/// `subscribe` about `Card::"<id>"`, within its board.
pub fn live_card(cards: &Cards, feed: Arc<dyn EventFeed>) -> LiveResource<Card> {
    let cards = cards.clone();
    LiveResource::<Card>::of("id", move |id: CardId, cx: Context| {
        let cards = cards.clone();
        async move {
            let card = cards.fetch(id, &cx).await?;
            Ok((card.version(), card_resource(&card)))
        }
    })
    .feed(feed)
}
