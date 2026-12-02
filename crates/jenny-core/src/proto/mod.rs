//! Protobuf contracts derived from DTOs (ADR-021).
//!
//! With the `protobuf` feature, `#[derive(Dto)]` makes a struct a [`prost::Message`]
//! and a [`ProtoMessage`], and a unit enum a [`ProtoEnum`]. The DTO stays the Rust
//! type, and the `.proto` is derived from it: a [`ProtoContract`] collects the
//! descriptors the derives emit and renders the file, and a test compares that file
//! with the committed copy, failing on a breaking change.
//!
//! ```ignore
//! use jenny::proto::ProtoContract;
//!
//! #[test]
//! fn the_committed_contract_is_current() {
//!     ProtoContract::new("notes.v1")
//!         .message::<NoteRequest>()
//!         .message::<NoteResponse>()
//!         .assert_committed(concat!(env!("CARGO_MANIFEST_DIR"), "/proto/notes.v1.proto"));
//! }
//! ```
//!
//! Run the test with `UPDATE_PROTO=1` to write the file after a deliberate change. The
//! rest of the time it fails whenever the rendered contract differs from the committed
//! one, lists what would break clients, and prints the new text.
//!
//! The module sits outside [`domain`](crate::domain) and [`port`](crate::port): DTOs
//! belong to inbound adapters, and only they and tests use it.

mod codec;
mod contract;
pub mod descriptor;
pub mod json;

pub use contract::{ContractError, Incompatible, ProtoContract};
pub use descriptor::{
    EnumDescriptor, EnumValueDescriptor, FieldDescriptor, FieldType, Label, MessageDescriptor,
    MethodDescriptor, Scalar, ServiceDescriptor, WellKnown,
};
pub use prost::Message;

/// What `#[derive(Dto)]` emits calls into. Not part of the API.
#[doc(hidden)]
pub mod __private {
    pub use super::codec::*;
}

/// A message with a descriptor: a struct deriving `Dto`, or an enum with data, whose
/// variants become a `oneof`.
///
/// `Default` is the value decoding starts from, as for every prost message. A unit enum
/// in a field needs one too, chosen with `#[default]`; a value missing from the wire is
/// refused before that default is ever seen.
pub trait ProtoMessage: Message + Default {
    fn descriptor() -> &'static MessageDescriptor;

    /// Merge one field, recording a required field's arrival as bit `n` of `seen`.
    #[doc(hidden)]
    fn __merge_field(
        &mut self,
        tag: u32,
        wire_type: prost::encoding::WireType,
        buf: &mut impl prost::bytes::Buf,
        ctx: prost::encoding::DecodeContext,
        seen: &mut u64,
    ) -> Result<(), prost::DecodeError>;

    /// Fail if a required field did not arrive.
    #[doc(hidden)]
    fn __finish(&self, seen: u64) -> Result<(), prost::DecodeError>;
}

/// A unit enum deriving `Dto`: a protobuf enum whose 0 is `…_UNSPECIFIED`, which, like
/// any number without a variant, decodes as an error.
pub trait ProtoEnum: Sized {
    fn descriptor() -> &'static EnumDescriptor;

    /// The variant's number, from `#[dto(tag = n)]`.
    fn number(&self) -> i32;

    /// The variant numbered `number`, if there is one.
    fn from_number(number: i32) -> Option<Self>;
}
