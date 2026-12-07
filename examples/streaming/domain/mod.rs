//! The hexagon. It imports jenny's domain and port types and serde: no web, database or
//! broker crate.
//!
//! Nothing in here knows that a card's events are streamed, or how: the events say what
//! happened and what they are about (`#[event(resource = board)]`), and the adapters
//! decide who hears of it.

pub mod event;
pub mod model;
pub mod port;
