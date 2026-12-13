//! The gRPC driving adapter of jenny (ADR-021).
//!
//! A service declares gRPC methods over its use cases with [`GrpcRoutes`], using the
//! same `#[derive(Dto)]` types as its REST handlers, and mounts them on a
//! [`GrpcAdapter`] under a resource name. `jenny-server` serves them beside REST on the
//! API listener (routed by `content-type: application/grpc…`), or on
//! `server.grpc.address`. There is no generated code: tonic's server side runs over
//! `tonic-prost`'s codec and the DTOs' own `prost::Message` impls, and the `.proto` is
//! rendered from the [`ProtoContract`](jenny_core::proto::ProtoContract) the services
//! register into.
//!
//! A gRPC call gets what a REST request gets, decided by the same code:
//!
//! | Concern | gRPC |
//! |---|---|
//! | request id | `x-request-id` metadata, minted when absent, echoed in the response |
//! | credentials | [`jenny_core::credentials::lift`] over the metadata, the peer and the connection's certificate |
//! | authentication | the `Authenticator` port ([`security::Authentication`]): `UNAUTHENTICATED`, or `UNAVAILABLE` with a retry hint |
//! | authorization | Cedar on action `/<service>/<method>`, resource `GrpcService::"<service>"` in the REST resource and adapter URNs ([`security`]): `PERMISSION_DENIED`, or `UNAVAILABLE` with a retry hint when the authorizer cannot decide now |
//! | failures | `DomainError` → `Status`, [`GrpcError`]; `Internal`'s and `Unavailable`'s detail logged, never sent |
//! | validation | `Validate` on the request message before the handler: `INVALID_ARGUMENT` with the issues |
//! | message size | `RESOURCE_EXHAUSTED` past the limit (`server.grpc.max_message_size`) |
//! | versions | an `expected_version` field in the request message, never metadata |
//! | listings | REST's filter syntax in string fields, [`listing`] |
//! | tracing | a `debug` span per call, continued from `traceparent`/`tracestate` |
//! | metrics | `rpc.server.call.duration`, and REST's authentication refusal counters |
//! | health, reflection | [`GrpcHealth`], [`GrpcReflection`]: ADR-020's `grpc_health` and `grpc_reflection` groups |
//! | streams | every server stream ends at the credential's expiry (`UNAUTHENTICATED`) and, when the adapter has limits ([`GrpcAdapter::stream_limits`], which `jenny-server` hands over with `streams`), counts against them (`RESOURCE_EXHAUSTED`), recorded in `jenny.streams.*`; with `streams`, event streams and live resources ([`streams`]) |
//!
//! ### Versions
//!
//! gRPC has no conditional requests, so an update that must not overwrite a change made
//! in between carries the version it read as a field of its request message, by
//! convention `uint64 expected_version` (with `#[serde(with = "jenny::proto::json::int64")]`
//! on the DTO), and hands it to the use case as REST's `IfMatch` does. A mismatch is
//! `DomainError::Stale`, `FAILED_PRECONDITION`.

#![forbid(unsafe_code)]

mod adapter;
mod codec;
/// Fuzz targets: one function per parser, asserting its invariants by panicking
/// (ADR-036). Compiled only for this crate's tests and under `cargo-fuzz`'s
/// `--cfg fuzzing`, never into a normal build.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
pub mod health;
mod listing;
pub mod reflection;
mod router;
mod routes;
pub mod security;
mod status;
#[cfg(feature = "streams")]
pub mod streams;

pub use adapter::GrpcAdapter;
pub use health::GrpcHealth;
pub use listing::listing;
pub use reflection::GrpcReflection;
pub use router::{GrpcRouter, OTHER, REQUEST_ID_HEADER};
pub use routes::{GrpcRoutes, State};
pub use status::{GrpcError, GrpcResult, RETRY_PUSHBACK, authentication_status, domain_status};

/// Whether `content_type` is gRPC's (`application/grpc`, `application/grpc+proto`, …),
/// what the shared listener routes on.
pub fn is_grpc(content_type: &str) -> bool {
    let content_type = content_type.trim();
    content_type
        .get(.."application/grpc".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("application/grpc"))
        && matches!(
            content_type.as_bytes().get("application/grpc".len()),
            None | Some(b'+' | b';')
        )
}

#[cfg(test)]
mod tests {
    #[test]
    fn grpc_content_types_are_recognised() {
        for yes in [
            "application/grpc",
            "application/grpc+proto",
            "Application/GRPC;x=y",
        ] {
            assert!(super::is_grpc(yes), "{yes}");
        }
        for no in [
            "application/json",
            "application/grpc-web",
            "application/grpcx",
            "",
        ] {
            assert!(!super::is_grpc(no), "{no}");
        }
    }
}
