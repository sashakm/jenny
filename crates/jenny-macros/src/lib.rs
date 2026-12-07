#![forbid(unsafe_code)]

mod aggregate;
mod dto;
mod query_format;
mod serde_attrs;
mod use_cases;
pub(crate) mod utils;

/// One set of field constraints; a `Validate` impl, an OpenAPI schema and a protobuf
/// message out of it.
///
/// For **inbound adapter DTOs**, where constraints are mechanical and would otherwise
/// be written twice — once for validation, once for the schema — and drift.
///
/// Not for domain types. The domain's answer to invalid values is a smart constructor
/// that refuses to build one, which is strictly stronger than a validation pass, and a
/// derive here would compete with the better pattern.
///
/// ```ignore
/// use jenny::Dto;
/// use serde::Deserialize;
///
/// /// A note to create.
/// #[derive(Deserialize, Dto)]
/// pub struct NoteRequest {
///     #[dto(not_empty, max_len = 120, example = "Shopping")]
///     title: String,
///
///     #[dto(max_len = 10_000)]
///     #[serde(default)]
///     body: String,
///
///     #[dto(min = 1, max = 5, description = "1 is most urgent")]
///     priority: Option<u8>,
/// }
/// ```
///
/// ### Field options
///
/// | Option | Applies to | Effect |
/// |---|---|---|
/// | `not_empty` | strings | non-blank once trimmed; `minLength: 1` |
/// | `min_len` / `max_len` | strings | character bounds; `minLength` / `maxLength` |
/// | `min` / `max` | numbers | inclusive bounds; `minimum` / `maximum` |
/// | `custom = path` | anything | `fn(&T) -> Result<(), String>` |
/// | `example` | anything | schema example |
/// | `description` | anything | schema description |
///
/// Constraints on an `Option<T>` apply to the value when present: absence is already
/// expressed by the type, and checking for it as well would contradict it. Fields that
/// are not `Option` and have no `#[serde(default)]` are marked required in the schema.
///
/// Fields are named as serde names them on the way in: `#[serde(rename = …)]` and the
/// container's `#[serde(rename_all = …)]` apply to schema properties and to validation
/// messages alike, so a client sending `firstName` reads `firstName: must not be empty`.
/// `#[serde(skip)]` fields are left out of the schema.
///
/// Container options are `title`, `description` (defaults to the doc comment),
/// `krate` — the path to the jenny facade, `::jenny` unless you say otherwise — and,
/// for protobuf, `reserved(…)`.
///
/// The OpenAPI half is emitted only when the `openapi` feature is on, and needs a direct
/// `utoipa` dependency on jenny's major. `chrono::DateTime`, `uuid::Uuid`, `Vec`s and
/// maps get their schemas from the derive itself, so a nested `Dto` works inside them.
///
/// ### Enums
///
/// An enum whose variants are all unit variants is a string schema listing serde's
/// names for them. One whose variants each hold exactly one value, `Circle(Circle)`, is a
/// `oneOf` of single-property objects, as serde writes it; its `Validate` checks the
/// variant's own `#[dto(…)]` constraints on the value, then the value's `Validate` if it
/// has one, reporting `Circle.radius`. Mixed enums and serde's `tag`, `content` and
/// `untagged` representations are refused: neither a schema nor a protobuf oneof could
/// describe the JSON.
///
/// ### Protobuf (`protobuf` feature, ADR-021)
///
/// A struct also becomes a `prost::Message` and a `jenny::proto::ProtoMessage`, a unit
/// enum a `jenny::proto::ProtoEnum`, and an enum with data a message holding a `oneof`.
/// The emitted code goes through `jenny::proto`, so a service needs no `prost` or
/// `prost-types` dependency of its own; `jenny::proto::Message` is prost's trait, for
/// `encode_to_vec` and `decode`. A [`ProtoContract`] renders the `.proto` from them.
///
/// ```ignore
/// /// A note to create.
/// #[derive(Default, Deserialize, Dto)]
/// #[dto(reserved(3, "priority"))]       // removed fields: never reuse the number
/// pub struct NoteRequest {
///     #[dto(tag = 1, not_empty)]
///     title: String,
///     #[dto(tag = 2)]
///     #[serde(default)]
///     body: String,
/// }
///
/// #[derive(Default, Clone, Copy, Deserialize, Dto)]
/// pub enum Status {
///     #[default]
///     #[dto(tag = 1)]
///     Open,                               // STATUS_UNSPECIFIED = 0 comes first
///     #[dto(tag = 2)]
///     Done,
/// }
/// ```
///
/// - **Every field has `#[dto(tag = n)]`**, its field number: 1 to 536 870 911, not
///   19 000 to 19 999, unique, and not in `reserved`. Numbering by declaration order
///   would make reordering two fields a silent break, so a missing tag is a compile
///   error. Without `protobuf`, tags are ignored, so a type can carry them either way.
///   `#[serde(skip)]` fields are left out and need none.
/// - **Types:** `String`, `bool`, `i32`, `i64`, `u32`, `u64`, `f32`, `f64` and
///   `Vec<u8>`/`bytes::Bytes` are the canonical scalars; `uuid::Uuid` is a `string`;
///   `chrono::DateTime<Utc>` a `google.protobuf.Timestamp`; `serde_json::Value` a
///   `google.protobuf.Value` and `serde_json::Map<String, Value>` a
///   `google.protobuf.Struct`, whose numbers are doubles, so an integer beyond 2^53
///   loses precision; another `Dto` a message or enum. `Option<T>` is proto3 `optional`,
///   `Vec<T>` `repeated` (packed for numbers, `bool`s and enums), and
///   `HashMap`/`BTreeMap<K, V>` a `map<K, V>`. Anything else does not compile, and the
///   error names the type.
/// - **Names:** the field's Rust name is its protobuf name, and serde's name (after
///   `rename` and `rename_all`) its `json_name`, so a proto3 JSON parser reads what serde
///   writes. An enum value is named as serde names the variant, so it must be a valid
///   protobuf identifier, and unique across the package's enums; the first value,
///   `<ENUM>_UNSPECIFIED = 0`, is added. A variant of an enum with data is a oneof
///   member named after it in snake case, the oneof after the enum.
/// - **Decoding:** an enum's 0 or a number without a variant is an error. So is a
///   missing field that holds a message, an enum, a UUID, a timestamp or a `Struct`,
///   is not an `Option` and has no serde default: proto3 cannot tell it from a default
///   Rust has no value for. A oneof with no member set is an error too. Decoding starts
///   from `Default`, so a message needs it, and so does a unit enum used as a plain
///   field; an enum with data needs a hand-written one. That `Default` must give every
///   field proto3's zero value (what `#[derive(Default)]` does): a zero is left off the
///   wire, so the decoder's starting value is what arrives. For the same reason
///   `#[serde(default = "path")]` is refused.
/// - **Serde options** the contract cannot describe do not compile: supported are, on the
///   container, `rename_all`, `default`, `deny_unknown_fields`, `rename`, `bound`,
///   `crate` and `expecting`; on fields `rename`, `default`, `skip`,
///   `skip_serializing_if`, `alias`, `bound`, `borrow` and jenny's JSON helpers (below)
///   as `with`; on variants `rename`, `alias`, `bound` and the same helpers. `rename` and `rename_all` must name both directions the same.
///   `skip_serializing_if` must only skip what proto3 would read back as the same value
///   (`Option::is_none`, `Vec::is_empty`, a zero): a proto3 JSON reader takes a missing
///   field as its zero.
/// - Generic types, and enums with unit and data variants mixed, are refused.
///
/// - **Bytes and 64-bit integers** need jenny's JSON helper, since serde alone would
///   write bytes as an array of numbers where proto3 JSON has base64, and not read the
///   strings proto3 JSON may write for 64-bit integers. A `Vec<u8>` or `bytes::Bytes`
///   field, alone or in an `Option`, a `Vec` or a map's values, needs
///   `#[serde(with = "jenny::proto::json::bytes")]`, and an `i64` or `u64` one
///   `#[serde(with = "jenny::proto::json::int64")]`; an `Option` one also serde's
///   `default`. These are the only `with` allowed. `serde` is a helper attribute of
///   `Dto` as well, so a type without serde derives can carry them.
///
/// A `DateTime` outside the years 1 to 9999 encodes, but no proto3 parser, jenny's
/// included, accepts it.
///
/// [`ProtoContract`]: https://docs.rs/jenny/latest/jenny/proto/struct.ProtoContract.html
// `serde` is a helper attribute too, as it is for schemars: a DTO that only protobuf
// reads can still carry the `#[serde(with = …)]` its JSON would need.
#[proc_macro_derive(Dto, attributes(dto, serde))]
pub fn derive_dto(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    crate::dto::derive_dto_impl(input)
}

#[proc_macro_derive(QueryFormat, attributes(query))]
pub fn derive_entity(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    crate::query_format::derive_entity_impl(input)
}

/// `impl Aggregate` for a struct: the identity field, and a kind.
///
/// ```ignore
/// use jenny::Aggregate;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Serialize, Deserialize, Aggregate)]
/// pub struct Note {
///     id: NoteId,          // the field called `id`, or the one marked #[aggregate(id)]
///     title: NoteTitle,
/// }
/// // Note::KIND == "note"
/// ```
///
/// Options: `#[aggregate(kind = "...")]` on the struct overrides the kind, which
/// otherwise is the type name in snake case; `#[aggregate(id)]` on a field picks the
/// identity when it is not called `id`; `#[aggregate(scopes = <field>)]` on the struct
/// is `Aggregate::scopes`, from a field holding a `ScopeId`, an `Option<ScopeId>` or a
/// collection of them (ADR-022: `<kind>.updated` carries them);
/// `#[aggregate(krate = ...)]` is the path to the jenny facade, as for `Dto`.
#[proc_macro_derive(Aggregate, attributes(aggregate))]
pub fn derive_aggregate(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    crate::aggregate::derive_aggregate_impl(input)
}

/// `impl DomainEvent`: the event's name, and what it is about and where.
///
/// ```ignore
/// #[derive(Serialize, DomainEvent)]
/// pub struct NoteCreated { pub id: NoteId }            // "note.created"
///
/// #[derive(Serialize, DomainEvent)]
/// #[event(name = "note.archived.v2", resource = id, scopes = scopes)]
/// pub struct NoteArchived { pub id: NoteId, pub scopes: Vec<ScopeId> }
/// ```
///
/// The default name is the type name's words, lower case and dotted, so `NoteCreated`
/// becomes `note.created`. `resource = <field>` is `DomainEvent::resource`, the field's
/// `to_string()`; `scopes = <field>` is `DomainEvent::scopes`, from a field holding a
/// `ScopeId`, an `Option<ScopeId>` or a collection of them (ADR-022). Both name a field of
/// a struct. `#[event(krate = ...)]` is the path to the jenny facade.
#[proc_macro_derive(DomainEvent, attributes(event))]
pub fn derive_domain_event(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    crate::aggregate::derive_domain_event_impl(input)
}

/// Observe every use case in an `impl` block: a span and a duration measurement each,
/// labelled with the outcome.
///
/// ```ignore
/// #[jenny::use_cases]
/// impl Notes {
///     pub async fn archive(&self, id: NoteId, cx: &Context) -> DomainResult<()> {
///         // runs inside a `use_case` span named `notes.archive`, carrying
///         // `cx.request_id()`, and reports `ok` or the `DomainError` kind
///     }
/// }
/// ```
///
/// Every `pub async fn` is wrapped; private and synchronous methods are helpers and
/// stay as written. A wrapped method must return a `Result` whose error implements
/// `UseCaseError`, which `DomainError` does.
///
/// The body is moved into an `async` block unchanged, so `?` and `return` behave as
/// before. Nothing else is generated: no trait, no struct, no registration. The
/// dependency graph is still the struct's fields, which is what ADR-001 requires of a
/// macro (ADR-012).
///
/// Options: `#[use_cases(name = "...")]` replaces the span prefix, which is otherwise
/// the type name in snake case; `#[use_cases(krate = ...)]` is the path to the jenny
/// facade. On a method, `#[use_case(name = "...")]` renames it in the span and
/// `#[use_case(skip)]` leaves it alone.
#[proc_macro_attribute]
pub fn use_cases(
    attr: proc_macro::TokenStream,
    item: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    crate::use_cases::use_cases_impl(attr, item)
}
