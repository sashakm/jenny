//! What a protobuf message or enum looks like, as `#[derive(Dto)]` describes it.
//!
//! Plain `'static` data: the derive writes one descriptor per type into a `static`,
//! and [`ProtoContract`](super::ProtoContract) walks them to render the `.proto`. Nested
//! types are reached through function pointers, so a descriptor never needs to know
//! where the types it refers to are defined.
//!
//! The structs are built by the derive with struct literals, so they are not
//! `#[non_exhaustive]`; write them by hand only if you implement
//! [`ProtoMessage`](super::ProtoMessage) yourself.

/// A message: a struct deriving `Dto`, or the wrapper message of an enum with data.
#[derive(Debug)]
pub struct MessageDescriptor {
    /// The message's name in the package, the Rust type's name.
    pub name: &'static str,
    /// The type's doc comment, one entry per line.
    pub doc: &'static [&'static str],
    /// Every field, in declaration order.
    pub fields: &'static [FieldDescriptor],
    /// For the wrapper of an enum with data: the name of the `oneof` all fields are in.
    pub oneof: Option<&'static str>,
    /// Field numbers that must never be used again (`#[dto(reserved(…))]`).
    pub reserved_numbers: &'static [u32],
    /// Field names that must never be used again.
    pub reserved_names: &'static [&'static str],
}

/// One field of a message.
#[derive(Debug)]
pub struct FieldDescriptor {
    /// The protobuf field name: the Rust field's name, or the variant's in snake case.
    pub name: &'static str,
    /// The name serde gives the field in JSON, written into the `.proto` as `json_name`.
    pub json_name: &'static str,
    /// The field number, from `#[dto(tag = n)]`.
    pub number: u32,
    pub label: Label,
    pub ty: FieldType,
    /// The field's doc comment, one entry per line.
    pub doc: &'static [&'static str],
}

/// How many values a field holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Label {
    /// Exactly one: a field that is not an `Option`, or a `oneof` member.
    Singular,
    /// An `Option<T>`: proto3 `optional`, or a plain message field.
    Optional,
    /// A `Vec<T>`: `repeated`, packed for numbers, `bool`s and enums.
    Repeated,
}

/// The type of a field's values.
#[derive(Clone, Copy, Debug)]
pub enum FieldType {
    Scalar(Scalar),
    /// Another message, by its descriptor.
    Message(fn() -> &'static MessageDescriptor),
    /// An enum, by its descriptor.
    Enum(fn() -> &'static EnumDescriptor),
    WellKnown(WellKnown),
    /// `map<K, V>`: a `HashMap` or `BTreeMap`. The key is always a scalar.
    Map(&'static FieldType, &'static FieldType),
}

/// protobuf's scalar types that jenny maps Rust types onto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scalar {
    Double,
    Float,
    Int32,
    Int64,
    Uint32,
    Uint64,
    Bool,
    String,
    Bytes,
}

/// The well-known types from `google/protobuf/*.proto` that jenny maps Rust types onto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WellKnown {
    /// `chrono::DateTime<Utc>`.
    Timestamp,
    /// `serde_json::Value`.
    Value,
    /// `serde_json::Map<String, serde_json::Value>`.
    Struct,
}

/// An enum: a unit enum deriving `Dto`.
#[derive(Debug)]
pub struct EnumDescriptor {
    /// The enum's name in the package, the Rust type's name.
    pub name: &'static str,
    /// The type's doc comment, one entry per line.
    pub doc: &'static [&'static str],
    /// The `<NAME>_UNSPECIFIED` value numbered 0, which decodes as an error.
    pub unspecified: &'static str,
    /// The variants, in declaration order, each numbered by `#[dto(tag = n)]`.
    pub values: &'static [EnumValueDescriptor],
    /// Numbers that must never be used again (`#[dto(reserved(…))]`).
    pub reserved_numbers: &'static [u32],
    /// Value names that must never be used again.
    pub reserved_names: &'static [&'static str],
}

/// One value of an enum.
#[derive(Debug)]
pub struct EnumValueDescriptor {
    /// The name serde gives the variant, so that proto3 JSON and serde agree on it.
    pub name: &'static str,
    pub number: i32,
    /// The variant's doc comment, one entry per line.
    pub doc: &'static [&'static str],
}

impl Scalar {
    /// The type's name in a `.proto` file.
    pub fn proto_name(self) -> &'static str {
        match self {
            Scalar::Double => "double",
            Scalar::Float => "float",
            Scalar::Int32 => "int32",
            Scalar::Int64 => "int64",
            Scalar::Uint32 => "uint32",
            Scalar::Uint64 => "uint64",
            Scalar::Bool => "bool",
            Scalar::String => "string",
            Scalar::Bytes => "bytes",
        }
    }
}

impl WellKnown {
    /// The type's full name in a `.proto` file.
    pub fn proto_name(self) -> &'static str {
        match self {
            WellKnown::Timestamp => "google.protobuf.Timestamp",
            WellKnown::Value => "google.protobuf.Value",
            WellKnown::Struct => "google.protobuf.Struct",
        }
    }

    /// The file a `.proto` must import to use the type.
    pub fn import(self) -> &'static str {
        match self {
            WellKnown::Timestamp => "google/protobuf/timestamp.proto",
            WellKnown::Value | WellKnown::Struct => "google/protobuf/struct.proto",
        }
    }
}

impl FieldType {
    /// The type's name in a `.proto` file, as a field of this type declares it.
    pub fn proto_name(&self) -> String {
        match self {
            FieldType::Scalar(scalar) => scalar.proto_name().to_string(),
            FieldType::Message(descriptor) => descriptor().name.to_string(),
            FieldType::Enum(descriptor) => descriptor().name.to_string(),
            FieldType::WellKnown(known) => known.proto_name().to_string(),
            FieldType::Map(key, value) => {
                format!("map<{}, {}>", key.proto_name(), value.proto_name())
            }
        }
    }

    /// Whether a value of this type is a message on the wire, so that `optional` is
    /// implied rather than written.
    pub fn is_message(&self) -> bool {
        matches!(self, FieldType::Message(_) | FieldType::WellKnown(_))
    }
}

/// A gRPC service, as a driving adapter's builder (`jenny_grpc::GrpcRoutes`) registers it
/// into a [`ProtoContract`](super::ProtoContract), so the rendered `.proto` contains it.
///
/// Built at runtime, unlike the message descriptors: the methods come from code, not
/// from a derive.
#[derive(Clone, Debug)]
pub struct ServiceDescriptor {
    /// The full name, `<package>.<Service>`: `notes.v1.Notes`.
    pub name: String,
    /// Doc comment lines, rendered above the service.
    pub doc: Vec<String>,
    /// Every method, in the order they were declared.
    pub methods: Vec<MethodDescriptor>,
}

/// One method of a [`ServiceDescriptor`].
#[derive(Clone, Debug)]
pub struct MethodDescriptor {
    /// The method's name in the service: `Get`.
    pub name: String,
    /// The request message.
    pub input: &'static MessageDescriptor,
    /// The response message, or each message of a response stream.
    pub output: &'static MessageDescriptor,
    pub client_streaming: bool,
    pub server_streaming: bool,
}

impl ServiceDescriptor {
    /// A service with no methods yet. `name` is the full name, package included.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            doc: Vec::new(),
            methods: Vec::new(),
        }
    }

    /// The package part of the name: `notes.v1` of `notes.v1.Notes`, empty without one.
    pub fn package(&self) -> &str {
        self.name
            .rsplit_once('.')
            .map_or("", |(package, _)| package)
    }

    /// The name inside the package: `Notes`.
    pub fn short_name(&self) -> &str {
        self.name
            .rsplit_once('.')
            .map_or(&self.name, |(_, name)| name)
    }

    /// The method named `name`, if there is one.
    pub fn method(&self, name: &str) -> Option<&MethodDescriptor> {
        self.methods.iter().find(|method| method.name == name)
    }
}

impl MethodDescriptor {
    /// The method's path on the wire, `/<package>.<Service>/<Method>`, which is also the
    /// action Cedar is asked about (ADR-021, Decisions 9).
    pub fn path(&self, service: &ServiceDescriptor) -> String {
        format!("/{}/{}", service.name, self.name)
    }
}
