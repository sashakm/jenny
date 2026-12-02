//! `grpc.reflection.v1` and `v1alpha`, answered from the `ProtoContract`s (ADR-020's
//! `grpc_reflection` group, off by default: it hands out the whole contract).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use futures::StreamExt as _;
use futures::future::BoxFuture;
use jenny_core::proto::{
    FieldType, Label, MessageDescriptor, ProtoContract, Scalar, ServiceDescriptor, WellKnown,
};
use prost::Message as _;
use prost_types::field_descriptor_proto::{Label as ProtoLabel, Type};
use prost_types::{
    DescriptorProto, EnumDescriptorProto, EnumValueDescriptorProto, FieldDescriptorProto,
    FileDescriptorProto, MessageOptions, MethodDescriptorProto, OneofDescriptorProto,
    ServiceDescriptorProto,
};
use tonic::Status;
use tonic::server::Grpc;
use tonic_prost::ProstCodec;

use crate::router::FrameworkService;
use crate::routes::{Call, GrpcResponse, Method, Once, UntilStopped, limited};

/// The current reflection service's full name.
pub const REFLECTION_SERVICE: &str = "grpc.reflection.v1.ServerReflection";
/// The earlier name, which `grpcurl` and other clients still ask first or only.
pub const REFLECTION_SERVICE_V1ALPHA: &str = "grpc.reflection.v1alpha.ServerReflection";

/// `ServerReflectionRequest`, the same on the wire in both versions.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ServerReflectionRequest {
    #[prost(string, tag = "1")]
    pub host: String,
    #[prost(oneof = "MessageRequest", tags = "3, 4, 5, 6, 7")]
    pub message_request: Option<MessageRequest>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum MessageRequest {
    #[prost(string, tag = "3")]
    FileByFilename(String),
    #[prost(string, tag = "4")]
    FileContainingSymbol(String),
    #[prost(message, tag = "5")]
    FileContainingExtension(ExtensionRequest),
    #[prost(string, tag = "6")]
    AllExtensionNumbersOfType(String),
    #[prost(string, tag = "7")]
    ListServices(String),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ExtensionRequest {
    #[prost(string, tag = "1")]
    pub containing_type: String,
    #[prost(int32, tag = "2")]
    pub extension_number: i32,
}

/// `ServerReflectionResponse`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ServerReflectionResponse {
    #[prost(string, tag = "1")]
    pub valid_host: String,
    #[prost(message, optional, tag = "2")]
    pub original_request: Option<ServerReflectionRequest>,
    #[prost(oneof = "MessageResponse", tags = "4, 5, 6, 7")]
    pub message_response: Option<MessageResponse>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum MessageResponse {
    #[prost(message, tag = "4")]
    FileDescriptorResponse(FileDescriptorResponse),
    #[prost(message, tag = "5")]
    AllExtensionNumbersResponse(ExtensionNumberResponse),
    #[prost(message, tag = "6")]
    ListServicesResponse(ListServiceResponse),
    #[prost(message, tag = "7")]
    ErrorResponse(ErrorResponse),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileDescriptorResponse {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub file_descriptor_proto: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ExtensionNumberResponse {
    #[prost(string, tag = "1")]
    pub base_type_name: String,
    #[prost(int32, repeated, tag = "2")]
    pub extension_number: Vec<i32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListServiceResponse {
    #[prost(message, repeated, tag = "1")]
    pub service: Vec<ServiceResponse>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ServiceResponse {
    #[prost(string, tag = "1")]
    pub name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ErrorResponse {
    #[prost(int32, tag = "1")]
    pub error_code: i32,
    #[prost(string, tag = "2")]
    pub error_message: String,
}

/// Reflection over the contracts of the registered adapters: their services, messages
/// and enums as `FileDescriptorProto`s, one file per package named `<package>.proto` as
/// `cargo jenny proto` writes it, plus the well-known types they import.
#[derive(Clone)]
pub struct GrpcReflection {
    index: Arc<Index>,
}

struct Index {
    /// Every service name to list, the framework's own included.
    services: Vec<String>,
    /// File name → encoded `FileDescriptorProto`, with the names of its dependencies.
    files: BTreeMap<String, (Vec<u8>, Vec<String>)>,
    /// Fully qualified symbol → file name.
    symbols: HashMap<String, String>,
}

impl GrpcReflection {
    /// Reflection over `contracts`, listing `also` (the health service, when served)
    /// beside their services and the reflection services themselves.
    pub fn new<'a>(
        contracts: impl IntoIterator<Item = &'a ProtoContract>,
        also: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut index = Index {
            services: also.into_iter().collect(),
            files: BTreeMap::new(),
            symbols: HashMap::new(),
        };
        index.services.push(REFLECTION_SERVICE.to_string());
        index.services.push(REFLECTION_SERVICE_V1ALPHA.to_string());
        let mut known = BTreeSet::new();
        for contract in contracts {
            let file = file_descriptor(contract);
            for import in &file.dependency {
                known.insert(import.clone());
            }
            index.add(file);
            index
                .services
                .extend(contract.services().map(|service| service.name.clone()));
        }
        for import in known {
            if let Some(file) = well_known(&import) {
                index.add(file);
            }
        }
        index.services.sort();
        index.services.dedup();
        Self {
            index: Arc::new(index),
        }
    }

    /// The full names `ListServices` answers.
    pub fn services(&self) -> &[String] {
        &self.index.services
    }

    pub(crate) fn into_services(self) -> Vec<FrameworkService> {
        [REFLECTION_SERVICE, REFLECTION_SERVICE_V1ALPHA]
            .into_iter()
            .map(|name| {
                let mut methods: HashMap<&'static str, Arc<dyn Method<()>>> = HashMap::new();
                methods.insert("ServerReflectionInfo", Arc::new(Info(self.index.clone())));
                FrameworkService { name, methods }
            })
            .collect()
    }
}

impl Index {
    fn add(&mut self, file: FileDescriptorProto) {
        let name = file.name().to_string();
        let package = file.package().to_string();
        let qualify = |symbol: &str| format!("{package}.{symbol}");
        for message in &file.message_type {
            self.symbols.insert(qualify(message.name()), name.clone());
            for nested in &message.nested_type {
                self.symbols.insert(
                    format!("{package}.{}.{}", message.name(), nested.name()),
                    name.clone(),
                );
            }
        }
        for enumeration in &file.enum_type {
            self.symbols
                .insert(qualify(enumeration.name()), name.clone());
        }
        for service in &file.service {
            self.symbols.insert(qualify(service.name()), name.clone());
            for method in &service.method {
                self.symbols.insert(
                    format!("{package}.{}.{}", service.name(), method.name()),
                    name.clone(),
                );
            }
        }
        let dependencies = file.dependency.clone();
        self.files
            .insert(name, (file.encode_to_vec(), dependencies));
    }

    /// The file and every file it imports, transitively, the file first.
    fn with_dependencies(&self, name: &str) -> Option<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut queue = vec![name.to_string()];
        while let Some(next) = queue.pop() {
            if !seen.insert(next.clone()) {
                continue;
            }
            let (bytes, dependencies) = self.files.get(&next)?;
            out.push(bytes.clone());
            queue.extend(dependencies.iter().cloned());
        }
        Some(out)
    }

    fn answer(&self, request: ServerReflectionRequest) -> ServerReflectionResponse {
        let not_found = |what: String| {
            MessageResponse::ErrorResponse(ErrorResponse {
                error_code: tonic::Code::NotFound as i32,
                error_message: what,
            })
        };
        let files = |name: &str| {
            self.with_dependencies(name).map(|file_descriptor_proto| {
                MessageResponse::FileDescriptorResponse(FileDescriptorResponse {
                    file_descriptor_proto,
                })
            })
        };
        let response = match &request.message_request {
            Some(MessageRequest::ListServices(_)) => {
                MessageResponse::ListServicesResponse(ListServiceResponse {
                    service: self
                        .services
                        .iter()
                        .map(|name| ServiceResponse { name: name.clone() })
                        .collect(),
                })
            }
            Some(MessageRequest::FileByFilename(name)) => {
                files(name).unwrap_or_else(|| not_found(format!("no file `{name}`")))
            }
            Some(MessageRequest::FileContainingSymbol(symbol)) => self
                .symbols
                .get(symbol.trim_start_matches('.'))
                .and_then(|file| files(file))
                .unwrap_or_else(|| not_found(format!("no symbol `{symbol}`"))),
            Some(MessageRequest::AllExtensionNumbersOfType(name))
                if self.symbols.contains_key(name.trim_start_matches('.')) =>
            {
                // proto3 has no extensions.
                MessageResponse::AllExtensionNumbersResponse(ExtensionNumberResponse {
                    base_type_name: name.clone(),
                    extension_number: Vec::new(),
                })
            }
            Some(MessageRequest::AllExtensionNumbersOfType(name)) => {
                not_found(format!("no type `{name}`"))
            }
            Some(MessageRequest::FileContainingExtension(extension)) => not_found(format!(
                "no extension {} of `{}`",
                extension.extension_number, extension.containing_type
            )),
            None => MessageResponse::ErrorResponse(ErrorResponse {
                error_code: tonic::Code::InvalidArgument as i32,
                error_message: "the request asks nothing".to_string(),
            }),
        };
        ServerReflectionResponse {
            valid_host: request.host.clone(),
            original_request: Some(request),
            message_response: Some(response),
        }
    }
}

struct Info(Arc<Index>);

impl Method<()> for Info {
    fn call(&self, (): (), call: Call) -> BoxFuture<'static, GrpcResponse> {
        let index = self.0.clone();
        Box::pin(async move {
            let once = Once::new(index);
            let stopping = call.stopping.clone();
            let service = tower::service_fn(
                move |request: tonic::Request<tonic::Streaming<ServerReflectionRequest>>| {
                    let taken = once.take();
                    let stopping = stopping.clone();
                    async move {
                        let index = taken?;
                        let answers = request
                            .into_inner()
                            .map(move |request| request.map(|request| index.answer(request)));
                        Ok::<_, Status>(tonic::Response::new(UntilStopped::new(
                            Box::pin(answers),
                            stopping,
                        )))
                    }
                },
            );
            Grpc::new(ProstCodec::<
                ServerReflectionResponse,
                ServerReflectionRequest,
            >::default())
            .max_decoding_message_size(call.limit)
            .streaming(service, limited(call.request, call.limit))
            .await
        })
    }
}

/// The contract as `protoc` would describe the file `ProtoContract::render` writes.
pub fn file_descriptor(contract: &ProtoContract) -> FileDescriptorProto {
    let package = contract.package().to_string();
    let mut imports = BTreeSet::new();
    let messages: Vec<DescriptorProto> = contract
        .messages()
        .map(|message| message_descriptor(&package, message, &mut imports))
        .collect();
    let enums = contract
        .enums()
        .map(|descriptor| EnumDescriptorProto {
            name: Some(descriptor.name.to_string()),
            value: std::iter::once(EnumValueDescriptorProto {
                name: Some(descriptor.unspecified.to_string()),
                number: Some(0),
                options: None,
            })
            .chain(
                descriptor
                    .values
                    .iter()
                    .map(|value| EnumValueDescriptorProto {
                        name: Some(value.name.to_string()),
                        number: Some(value.number),
                        options: None,
                    }),
            )
            .collect(),
            ..Default::default()
        })
        .collect();
    let services = contract
        .services()
        .map(|service| service_descriptor(&package, service))
        .collect();
    FileDescriptorProto {
        name: Some(format!("{package}.proto")),
        package: Some(package),
        dependency: imports.into_iter().collect(),
        message_type: messages,
        enum_type: enums,
        service: services,
        syntax: Some("proto3".to_string()),
        ..Default::default()
    }
}

fn service_descriptor(package: &str, service: &ServiceDescriptor) -> ServiceDescriptorProto {
    ServiceDescriptorProto {
        name: Some(service.short_name().to_string()),
        method: service
            .methods
            .iter()
            .map(|method| MethodDescriptorProto {
                name: Some(method.name.clone()),
                input_type: Some(format!(".{package}.{}", method.input.name)),
                output_type: Some(format!(".{package}.{}", method.output.name)),
                client_streaming: Some(method.client_streaming),
                server_streaming: Some(method.server_streaming),
                options: None,
            })
            .collect(),
        options: None,
    }
}

fn message_descriptor(
    package: &str,
    message: &MessageDescriptor,
    imports: &mut BTreeSet<String>,
) -> DescriptorProto {
    let mut descriptor = DescriptorProto {
        name: Some(message.name.to_string()),
        ..Default::default()
    };
    if let Some(oneof) = message.oneof {
        descriptor.oneof_decl.push(OneofDescriptorProto {
            name: Some(oneof.to_string()),
            options: None,
        });
    }
    // Synthetic oneofs of proto3 `optional` come after the real ones.
    let mut synthetic = Vec::new();
    for field in message.fields {
        let mut proto = FieldDescriptorProto {
            name: Some(field.name.to_string()),
            number: Some(field.number as i32),
            json_name: Some(field.json_name.to_string()),
            label: Some(match field.label {
                Label::Repeated => ProtoLabel::Repeated,
                _ => ProtoLabel::Optional,
            } as i32),
            ..Default::default()
        };
        match field.ty {
            FieldType::Map(key, value) => {
                let entry = format!("{}Entry", camel(field.name));
                descriptor.nested_type.push(DescriptorProto {
                    name: Some(entry.clone()),
                    field: vec![
                        entry_field("key", 1, key, package, imports),
                        entry_field("value", 2, value, package, imports),
                    ],
                    options: Some(MessageOptions {
                        map_entry: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                proto.label = Some(ProtoLabel::Repeated as i32);
                proto.r#type = Some(Type::Message as i32);
                proto.type_name = Some(format!(".{package}.{}.{entry}", message.name));
            }
            ty => set_type(&mut proto, &ty, package, imports),
        }
        if message.oneof.is_some() {
            proto.oneof_index = Some(0);
        } else if field.label == Label::Optional && !field.ty.is_message() {
            proto.proto3_optional = Some(true);
            synthetic.push((field.name, descriptor.field.len()));
        }
        descriptor.field.push(proto);
    }
    for (name, at) in synthetic {
        descriptor.field[at].oneof_index = Some(descriptor.oneof_decl.len() as i32);
        descriptor.oneof_decl.push(OneofDescriptorProto {
            name: Some(format!("_{name}")),
            options: None,
        });
    }
    descriptor.reserved_name = message
        .reserved_names
        .iter()
        .map(ToString::to_string)
        .collect();
    descriptor.reserved_range = message
        .reserved_numbers
        .iter()
        .map(|&number| prost_types::descriptor_proto::ReservedRange {
            start: Some(number as i32),
            end: Some(number as i32 + 1),
        })
        .collect();
    descriptor
}

fn entry_field(
    name: &str,
    number: i32,
    ty: &FieldType,
    package: &str,
    imports: &mut BTreeSet<String>,
) -> FieldDescriptorProto {
    let mut field = FieldDescriptorProto {
        name: Some(name.to_string()),
        number: Some(number),
        json_name: Some(name.to_string()),
        label: Some(ProtoLabel::Optional as i32),
        ..Default::default()
    };
    set_type(&mut field, ty, package, imports);
    field
}

fn set_type(
    field: &mut FieldDescriptorProto,
    ty: &FieldType,
    package: &str,
    imports: &mut BTreeSet<String>,
) {
    let (kind, name) = match ty {
        FieldType::Scalar(scalar) => (scalar_type(*scalar), None),
        FieldType::Message(descriptor) => (
            Type::Message,
            Some(format!(".{package}.{}", descriptor().name)),
        ),
        FieldType::Enum(descriptor) => (
            Type::Enum,
            Some(format!(".{package}.{}", descriptor().name)),
        ),
        FieldType::WellKnown(known) => {
            imports.insert(known.import().to_string());
            (Type::Message, Some(format!(".{}", known.proto_name())))
        }
        // A map's value is never a map: the derive refuses it.
        FieldType::Map(..) => (Type::Message, None),
    };
    field.r#type = Some(kind as i32);
    field.type_name = name;
}

fn scalar_type(scalar: Scalar) -> Type {
    match scalar {
        Scalar::Double => Type::Double,
        Scalar::Float => Type::Float,
        Scalar::Int32 => Type::Int32,
        Scalar::Int64 => Type::Int64,
        Scalar::Uint32 => Type::Uint32,
        Scalar::Uint64 => Type::Uint64,
        Scalar::Bool => Type::Bool,
        Scalar::String => Type::String,
        Scalar::Bytes => Type::Bytes,
    }
}

/// `CountsEntry`'s `Counts` from `counts`, as `protoc` names a map's entry type.
fn camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = true;
    for c in name.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// The well-known types jenny maps onto, described as their own files are.
fn well_known(file: &str) -> Option<FileDescriptorProto> {
    let field = |name: &str, number: i32, label: ProtoLabel, ty: Type, type_name: Option<&str>| {
        FieldDescriptorProto {
            name: Some(name.to_string()),
            number: Some(number),
            json_name: Some(camel_lower(name)),
            label: Some(label as i32),
            r#type: Some(ty as i32),
            type_name: type_name.map(ToString::to_string),
            ..Default::default()
        }
    };
    let message = |name: &str, fields: Vec<FieldDescriptorProto>| DescriptorProto {
        name: Some(name.to_string()),
        field: fields,
        ..Default::default()
    };
    let opt = ProtoLabel::Optional;
    let package = Some("google.protobuf".to_string());
    match file {
        _ if file == WellKnown::Timestamp.import() => Some(FileDescriptorProto {
            name: Some(file.to_string()),
            package,
            message_type: vec![message(
                "Timestamp",
                vec![
                    field("seconds", 1, opt, Type::Int64, None),
                    field("nanos", 2, opt, Type::Int32, None),
                ],
            )],
            syntax: Some("proto3".to_string()),
            ..Default::default()
        }),
        _ if file == WellKnown::Struct.import() => {
            let mut structure = message(
                "Struct",
                vec![field(
                    "fields",
                    1,
                    ProtoLabel::Repeated,
                    Type::Message,
                    Some(".google.protobuf.Struct.FieldsEntry"),
                )],
            );
            structure.nested_type.push(DescriptorProto {
                options: Some(MessageOptions {
                    map_entry: Some(true),
                    ..Default::default()
                }),
                ..message(
                    "FieldsEntry",
                    vec![
                        field("key", 1, opt, Type::String, None),
                        field(
                            "value",
                            2,
                            opt,
                            Type::Message,
                            Some(".google.protobuf.Value"),
                        ),
                    ],
                )
            });
            let mut value = message(
                "Value",
                vec![
                    field(
                        "null_value",
                        1,
                        opt,
                        Type::Enum,
                        Some(".google.protobuf.NullValue"),
                    ),
                    field("number_value", 2, opt, Type::Double, None),
                    field("string_value", 3, opt, Type::String, None),
                    field("bool_value", 4, opt, Type::Bool, None),
                    field(
                        "struct_value",
                        5,
                        opt,
                        Type::Message,
                        Some(".google.protobuf.Struct"),
                    ),
                    field(
                        "list_value",
                        6,
                        opt,
                        Type::Message,
                        Some(".google.protobuf.ListValue"),
                    ),
                ],
            );
            for kind in &mut value.field {
                kind.oneof_index = Some(0);
            }
            value.oneof_decl.push(OneofDescriptorProto {
                name: Some("kind".to_string()),
                options: None,
            });
            Some(FileDescriptorProto {
                name: Some(file.to_string()),
                package,
                message_type: vec![
                    structure,
                    value,
                    message(
                        "ListValue",
                        vec![field(
                            "values",
                            1,
                            ProtoLabel::Repeated,
                            Type::Message,
                            Some(".google.protobuf.Value"),
                        )],
                    ),
                ],
                enum_type: vec![EnumDescriptorProto {
                    name: Some("NullValue".to_string()),
                    value: vec![EnumValueDescriptorProto {
                        name: Some("NULL_VALUE".to_string()),
                        number: Some(0),
                        options: None,
                    }],
                    ..Default::default()
                }],
                syntax: Some("proto3".to_string()),
                ..Default::default()
            })
        }
        _ => None,
    }
}

/// `numberValue` from `number_value`, protoc's default `json_name`.
fn camel_lower(name: &str) -> String {
    let camel = camel(name);
    let mut chars = camel.chars();
    chars
        .next()
        .map(|first| first.to_lowercase().chain(chars).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_protoc() {
        assert_eq!(camel("counts"), "Counts");
        assert_eq!(camel("by_tag"), "ByTag");
        assert_eq!(camel_lower("number_value"), "numberValue");
    }

    #[test]
    fn the_well_known_files_describe_their_types() {
        let timestamp = well_known("google/protobuf/timestamp.proto").unwrap();
        assert_eq!(timestamp.message_type[0].name(), "Timestamp");
        let structure = well_known("google/protobuf/struct.proto").unwrap();
        let names: Vec<_> = structure.message_type.iter().map(|m| m.name()).collect();
        assert_eq!(names, ["Struct", "Value", "ListValue"]);
        assert!(well_known("other.proto").is_none());
    }
}
