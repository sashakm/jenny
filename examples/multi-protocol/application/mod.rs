//! Use cases: orchestration, and nothing else. No HTTP, protobuf or gRPC type is
//! named in this ring: both inbound adapters convert into [`bookmarks::BookmarkContents`]
//! and call the same methods.

pub mod bookmarks;
