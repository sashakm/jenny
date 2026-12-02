//! `#[derive(Dto)]`: one set of field attributes, up to three consumers.
//!
//! Validation is always emitted. The OpenAPI schema (`openapi`) and the protobuf
//! message (`protobuf`, ADR-021) depend on features of this crate, decided when it is
//! compiled: emitting `#[cfg(feature = …)]` into the caller instead would silently
//! vanish in any crate that happens not to define a feature by that name.
//!
//! Every emitter reads the same walk of the type: each field's wire name (after
//! serde's renames), its type and its options.

use darling::{FromAttributes, FromMeta};
use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Fields, Lit, Type, parse_macro_input};

use crate::serde_attrs::{self, JsonHelper, SerdeContainer, SerdeField};
use crate::utils::apply_casing;

/// What this build of the derive emits besides validation.
#[derive(Clone, Copy)]
pub(crate) struct Features {
    pub(crate) openapi: bool,
    pub(crate) protobuf: bool,
}

impl Features {
    fn of_this_build() -> Self {
        Self {
            openapi: cfg!(feature = "openapi"),
            protobuf: cfg!(feature = "protobuf"),
        }
    }
}

/// Container-level `#[dto(...)]` options.
#[derive(Default, FromAttributes)]
#[darling(attributes(dto), default)]
struct DtoContainer {
    /// Schema title. Defaults to the type name.
    title: Option<String>,
    /// Schema description. Defaults to the type's doc comment, if any.
    description: Option<String>,
    /// Where to find `Validate` and `ValidationErrors`.
    ///
    /// Defaults to `::jenny`, the facade almost every service depends on. Crates that
    /// depend on `jenny-core` directly — the framework's own, mostly — pass
    /// `#[dto(krate = ::jenny_core)]`. A proc macro cannot discover what its caller
    /// named its dependencies, so this has to be sayable.
    krate: Option<syn::Path>,
    /// Field numbers (or enum values) and names that must never be used again.
    reserved: Reserved,
}

/// Field- and variant-level `#[dto(...)]` options.
#[derive(Default, FromAttributes)]
#[darling(attributes(dto), default)]
struct DtoField {
    /// The protobuf field number (or enum value). Ignored without `protobuf`.
    tag: Option<syn::LitInt>,
    /// String must not be empty once trimmed.
    not_empty: bool,
    /// Minimum length in characters.
    min_len: Option<usize>,
    /// Maximum length in characters.
    max_len: Option<usize>,
    /// Inclusive numeric lower bound.
    min: Option<Lit>,
    /// Inclusive numeric upper bound.
    max: Option<Lit>,
    /// Extra check: a path to `fn(&T) -> Result<(), String>`.
    custom: Option<syn::Path>,
    /// Example value for the schema.
    example: Option<Lit>,
    /// Field description for the schema.
    description: Option<String>,
}

/// `reserved(4, 7, "old")`.
#[derive(Default)]
struct Reserved {
    numbers: Vec<syn::LitInt>,
    names: Vec<syn::LitStr>,
}

impl FromMeta for Reserved {
    fn from_list(items: &[darling::ast::NestedMeta]) -> darling::Result<Self> {
        let mut reserved = Reserved::default();
        for item in items {
            match item {
                darling::ast::NestedMeta::Lit(Lit::Int(number)) => {
                    reserved.numbers.push(number.clone())
                }
                darling::ast::NestedMeta::Lit(Lit::Str(name)) => reserved.names.push(name.clone()),
                other => {
                    return Err(darling::Error::custom(
                        "reserved takes numbers and quoted names: reserved(4, 7, \"old\")",
                    )
                    .with_span(other));
                }
            }
        }
        Ok(reserved)
    }
}

pub(crate) fn derive_dto_impl(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand(&input, Features::of_this_build()) {
        Ok(tokens) => tokens.into(),
        Err(e) => e.write_errors().into(),
    }
}

/// What every emitter needs to know about the type.
struct Container<'a> {
    input: &'a DeriveInput,
    options: DtoContainer,
    serde: SerdeContainer,
    krate: syn::Path,
    features: Features,
}

pub(crate) fn expand(input: &DeriveInput, features: Features) -> darling::Result<TokenStream> {
    let options = DtoContainer::from_attributes(&input.attrs)?;
    let serde = serde_attrs::container(&input.attrs)?;
    let krate = options
        .krate
        .clone()
        .unwrap_or_else(|| syn::parse_quote!(::jenny));
    let container = Container {
        input,
        options,
        serde,
        krate,
        features,
    };

    match &input.data {
        Data::Struct(data) => {
            let Fields::Named(fields) = &data.fields else {
                return Err(darling::Error::custom(
                    "Dto needs named fields; a tuple struct has no field names to report in errors",
                )
                .with_span(&input.ident));
            };
            expand_struct(&container, fields)
        }
        Data::Enum(data) => expand_enum(&container, data),
        Data::Union(_) => Err(darling::Error::custom(
            "Dto can be derived for structs with named fields and for enums, not unions",
        )
        .with_span(&input.ident)),
    }
}

/// One field of a struct, as every emitter sees it.
struct FieldModel<'a> {
    ident: &'a syn::Ident,
    /// The name serde reads the field by.
    wire_name: String,
    ty: &'a Type,
    options: DtoField,
    serde: SerdeField,
    doc: Vec<String>,
}

fn expand_struct(container: &Container, fields: &syn::FieldsNamed) -> darling::Result<TokenStream> {
    let mut errors = darling::Error::accumulator();
    let mut model = Vec::new();
    for field in &fields.named {
        let Some(options) = errors.handle(DtoField::from_attributes(&field.attrs)) else {
            continue;
        };
        let Some(serde) = errors.handle(serde_attrs::field(&field.attrs).map_err(Into::into))
        else {
            continue;
        };
        let ident = field.ident.as_ref().expect("named field");
        let Some(wire_name) = errors.handle(wire_name(
            ident,
            serde.rename.as_deref(),
            container.serde.rename_all.as_deref(),
        )) else {
            continue;
        };
        model.push(FieldModel {
            ident,
            wire_name,
            ty: &field.ty,
            options,
            serde,
            doc: doc_lines(&field.attrs),
        });
    }
    errors.finish()?;

    let validations = model.iter().flat_map(|field| {
        let ident = field.ident;
        field_validation(
            quote!(self.#ident),
            &field.wire_name,
            field.ty,
            &field.options,
        )
    });
    let mut out = validate_impl(container, quote!(#(#validations)*));

    if container.features.openapi {
        out.extend(struct_schema(container, &model));
    }
    if container.features.protobuf {
        out.extend(or_errors(proto_struct(container, &model)));
    }
    Ok(out)
}

fn validate_impl(container: &Container, body: TokenStream) -> TokenStream {
    let krate = &container.krate;
    let ident = &container.input.ident;
    let (impl_generics, ty_generics, where_clause) = container.input.generics.split_for_impl();
    quote! {
        #[automatically_derived]
        impl #impl_generics #krate::domain::Validate for #ident #ty_generics #where_clause {
            fn validate(
                &self,
            ) -> ::core::result::Result<(), #krate::domain::ValidationErrors> {
                let mut __errors = #krate::domain::ValidationErrors::default();
                #body
                __errors.into_result()
            }
        }
    }
}

/// The protobuf half, or its errors beside the other impls: a missing tag should not
/// also report every `.validate()` call as missing.
fn or_errors(result: darling::Result<TokenStream>) -> TokenStream {
    result.unwrap_or_else(darling::Error::write_errors)
}

/// The name a field or variant has on the wire, which is the one a client needs to see.
fn wire_name(
    ident: &syn::Ident,
    rename: Option<&str>,
    rename_all: Option<&str>,
) -> darling::Result<String> {
    match (rename, rename_all) {
        (Some(rename), _) => Ok(rename.to_string()),
        (None, Some(casing)) => {
            apply_casing(casing, &ident.unraw().to_string()).map_err(|e| e.with_span(ident))
        }
        (None, None) => Ok(ident.unraw().to_string()),
    }
}

/// The validation statements for one value: `place` is a field (`self.title`) or a
/// dereferenced binding (`(*__payload)`).
fn field_validation(
    place: TokenStream,
    name_str: &str,
    ty: &Type,
    options: &DtoField,
) -> Vec<TokenStream> {
    let mut checks = Vec::new();

    // Every check reads a `__value` binding rather than inlining `&self.field`.
    // Inlining would generate `&self.title.trim().is_empty()`, which parses as
    // `&(…)` — a borrow of the result, not a borrow of the field.
    if options.not_empty {
        checks.push(quote! {
            if __value.trim().is_empty() {
                __errors.push_field(#name_str, "must not be empty");
            }
        });
    }
    if let Some(min) = options.min_len {
        checks.push(quote! {
            if __value.chars().count() < #min {
                __errors.push_field(#name_str, format!("must be at least {} characters", #min));
            }
        });
    }
    if let Some(max) = options.max_len {
        checks.push(quote! {
            if __value.chars().count() > #max {
                __errors.push_field(#name_str, format!("must be at most {} characters", #max));
            }
        });
    }
    if let Some(min) = &options.min {
        checks.push(quote! {
            if *__value < (#min as _) {
                __errors.push_field(#name_str, format!("must be at least {}", #min));
            }
        });
    }
    if let Some(max) = &options.max {
        checks.push(quote! {
            if *__value > (#max as _) {
                __errors.push_field(#name_str, format!("must be at most {}", #max));
            }
        });
    }
    if let Some(custom) = &options.custom {
        checks.push(quote! {
            if let Err(__reason) = #custom(__value) {
                __errors.push_field(#name_str, __reason);
            }
        });
    }

    if checks.is_empty() {
        return Vec::new();
    }

    // `Option<T>` constraints apply to the value when present, not to its absence —
    // absence is expressed by the type, and checking for it too would contradict it.
    if is_option(ty) {
        vec![quote! {
            if let Some(__value) = #place.as_ref() {
                #(#checks)*
            }
        }]
    } else {
        vec![quote! {
            {
                let __value = &#place;
                #(#checks)*
            }
        }]
    }
}

// ---------------------------------------------------------------------------------
// OpenAPI
// ---------------------------------------------------------------------------------

fn schema_header(container: &Container) -> (String, TokenStream) {
    let ident = &container.input.ident;
    let title = container
        .options
        .title
        .clone()
        .unwrap_or_else(|| ident.to_string());
    let description = container
        .options
        .description
        .clone()
        .or_else(|| doc_comment(&container.input.attrs))
        .map(|d| quote!(Some(#d)))
        .unwrap_or_else(|| quote!(None::<&str>));
    (title, description)
}

fn schema_impls(container: &Container, schema: TokenStream) -> TokenStream {
    let ident = &container.input.ident;
    let (impl_generics, ty_generics, where_clause) = container.input.generics.split_for_impl();
    let schema_name = ident.to_string();
    quote! {
        #[automatically_derived]
        impl #impl_generics ::utoipa::PartialSchema for #ident #ty_generics #where_clause {
            fn schema() -> ::utoipa::openapi::RefOr<::utoipa::openapi::schema::Schema> {
                #schema
            }
        }

        #[automatically_derived]
        impl #impl_generics ::utoipa::ToSchema for #ident #ty_generics #where_clause {
            fn name() -> ::std::borrow::Cow<'static, str> {
                ::std::borrow::Cow::Borrowed(#schema_name)
            }
        }
    }
}

fn struct_schema(container: &Container, model: &[FieldModel]) -> TokenStream {
    let (title, description) = schema_header(container);
    let mut properties = Vec::new();
    let mut required = Vec::new();
    for field in model {
        if field.serde.skip {
            continue;
        }
        properties.push(field_schema(&field.wire_name, field.ty, &field.options));
        if !is_option(field.ty) && !field.serde.default && !container.serde.default {
            let name = &field.wire_name;
            required.push(quote!(#name));
        }
    }
    schema_impls(
        container,
        quote! {
            #[allow(unused_mut)]
            let mut __object = ::utoipa::openapi::ObjectBuilder::new()
                .schema_type(::utoipa::openapi::schema::Type::Object)
                .title(Some(#title))
                .description(#description);
            #(#properties)*
            #( __object = __object.required(#required); )*
            ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::Object(
                __object.build(),
            ))
        },
    )
}

/// The schema property for one field, with the same constraints applied.
fn field_schema(name_str: &str, ty: &Type, options: &DtoField) -> TokenStream {
    let inner = inner_option_type(ty).unwrap_or(ty);

    let mut applications = Vec::new();
    if let Some(min) = options.min_len.or(options.not_empty.then_some(1)) {
        applications.push(quote!(__field.min_length = Some(#min);));
    }
    if let Some(max) = options.max_len {
        applications.push(quote!(__field.max_length = Some(#max);));
    }
    if let Some(min) = &options.min {
        let number = number_literal(min);
        applications.push(quote!(__field.minimum = Some(#number);));
    }
    if let Some(max) = &options.max {
        let number = number_literal(max);
        applications.push(quote!(__field.maximum = Some(#number);));
    }
    if let Some(description) = &options.description {
        applications.push(quote!(__field.description = Some(#description.to_string());));
    }
    if let Some(example) = &options.example {
        // `.into()` rather than `serde_json::json!`, so the caller need not depend on
        // serde_json just to write an example.
        applications.push(quote!(__field.examples.push(#example.into());));
    }

    let schema = type_schema(inner);
    quote! {
        __object = __object.property(#name_str, {
            let mut __schema = #schema;
            // Constraints only mean anything on a concrete object schema; a `$ref` to
            // a named type is left exactly as the referenced type defined it.
            if let ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::Object(
                ref mut __field,
            )) = __schema
            {
                #(#applications)*
            }
            __schema
        });
    }
}

/// The schema of a field's type. utoipa's `chrono` and `uuid` features only teach its
/// own derive these types by name, so they are named here too; collections are built
/// from their element's schema, so that a nested `Dto` works inside them. Anything else
/// is asked for its `PartialSchema`.
fn type_schema(ty: &Type) -> TokenStream {
    let string_with_format = |format: &str| {
        quote! {
            ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::Object(
                ::utoipa::openapi::ObjectBuilder::new()
                    .schema_type(::utoipa::openapi::schema::Type::String)
                    .format(Some(::utoipa::openapi::SchemaFormat::Custom(#format.to_string())))
                    .build(),
            ))
        }
    };
    let last = match ty {
        Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string()),
        _ => None,
    };
    match (last.as_deref(), shape(ty)) {
        (Some("DateTime"), _) => string_with_format("date-time"),
        (Some("Uuid"), _) => string_with_format("uuid"),
        // serde writes both as an array of numbers.
        (Some("Bytes"), _) => quote!(<::std::vec::Vec<u8> as ::utoipa::PartialSchema>::schema()),
        (Some("Map"), Shape::Singular(_)) => quote! {
            ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::Object(
                ::utoipa::openapi::ObjectBuilder::new()
                    .schema_type(::utoipa::openapi::schema::Type::Object)
                    .additional_properties(Some(
                        ::utoipa::openapi::schema::AdditionalProperties::<
                            ::utoipa::openapi::schema::Schema,
                        >::FreeForm(true),
                    ))
                    .build(),
            ))
        },
        (_, Shape::Optional(inner)) => type_schema(inner),
        (_, Shape::Repeated(inner)) => {
            let items = type_schema(inner);
            quote! {
                ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::Array(
                    ::utoipa::openapi::schema::ArrayBuilder::new().items(#items).build(),
                ))
            }
        }
        (_, Shape::Map(_, value)) => {
            let values = type_schema(value);
            quote! {
                ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::Object(
                    ::utoipa::openapi::ObjectBuilder::new()
                        .schema_type(::utoipa::openapi::schema::Type::Object)
                        .additional_properties(Some(#values))
                        .build(),
                ))
            }
        }
        _ => quote!(<#ty as ::utoipa::PartialSchema>::schema()),
    }
}

/// Render a numeric literal as a `utoipa::Number`, keeping integers integral.
fn number_literal(lit: &Lit) -> TokenStream {
    match lit {
        Lit::Int(value) => {
            let raw = value.base10_digits();
            let parsed: i64 = raw.parse().unwrap_or_default();
            quote!(::utoipa::Number::Int(#parsed as isize))
        }
        Lit::Float(value) => {
            let raw = value.base10_digits();
            let parsed: f64 = raw.parse().unwrap_or_default();
            quote!(::utoipa::Number::Float(#parsed))
        }
        other => {
            let tokens = other.to_token_stream();
            quote!(::utoipa::Number::Float(#tokens as f64))
        }
    }
}

// ---------------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------------

/// One variant of an enum, as every emitter sees it.
struct VariantModel<'a> {
    ident: &'a syn::Ident,
    wire_name: String,
    /// The one value a variant with data holds; `None` for a unit variant.
    payload: Option<&'a Type>,
    options: DtoField,
    serde: SerdeField,
    doc: Vec<String>,
}

fn expand_enum(container: &Container, data: &syn::DataEnum) -> darling::Result<TokenStream> {
    let ident = &container.input.ident;
    let mut errors = darling::Error::accumulator();

    // Serde's other representations put a tag or nothing where the variant's name was;
    // neither a schema nor a oneof could say so, so they are refused with or without
    // `protobuf`. Without a Dto, enums were not accepted at all.
    for (name, span) in &container.serde.unsupported {
        if ["tag", "content", "untagged"].contains(&name.as_str()) {
            errors.push(
                darling::Error::custom(format!(
                    "Dto supports serde's default, externally tagged enums only; \
                     `#[serde({name})]` changes the JSON into something a schema or a \
                     protobuf oneof cannot describe"
                ))
                .with_span(span),
            );
        }
    }
    if data.variants.is_empty() {
        errors.push(darling::Error::custom("Dto needs an enum with variants").with_span(ident));
    }

    let mut model = Vec::new();
    for variant in &data.variants {
        let Some(options) = errors.handle(DtoField::from_attributes(&variant.attrs)) else {
            continue;
        };
        let Some(serde) = errors.handle(serde_attrs::variant(&variant.attrs).map_err(Into::into))
        else {
            continue;
        };
        let Some(wire_name) = errors.handle(wire_name(
            &variant.ident,
            serde.rename.as_deref(),
            container.serde.rename_all.as_deref(),
        )) else {
            continue;
        };
        let payload = match &variant.fields {
            Fields::Unit => None,
            Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
                Some(&fields.unnamed.first().expect("one field").ty)
            }
            _ => {
                errors.push(
                    darling::Error::custom(
                        "a Dto enum's variants are all unit variants, or all hold exactly one \
                         value, `Variant(Payload)`; wrap several values in a struct deriving Dto",
                    )
                    .with_span(&variant.ident),
                );
                continue;
            }
        };
        model.push(VariantModel {
            ident: &variant.ident,
            wire_name,
            payload,
            options,
            serde,
            doc: doc_lines(&variant.attrs),
        });
    }
    let units = model.iter().filter(|v| v.payload.is_none()).count();
    if units != 0 && units != model.len() {
        errors.push(
            darling::Error::custom(
                "a Dto enum's variants are all unit variants, or all hold exactly one value: \
                 serde writes a unit variant as a string and the others as objects, which no \
                 one schema or protobuf type describes",
            )
            .with_span(ident),
        );
    }
    errors.finish()?;

    let unit = units == model.len();
    let mut out = validate_impl(container, enum_validation(container, &model));
    if container.features.openapi {
        out.extend(enum_schema(container, &model, unit));
    }
    if container.features.protobuf {
        out.extend(or_errors(if unit {
            proto_enum(container, &model)
        } else {
            proto_oneof(container, &model)
        }));
    }
    Ok(out)
}

/// A unit enum has nothing to check. A variant's payload gets the variant's own
/// constraints, and its `Validate` if it has one, with the variant's name in front.
fn enum_validation(container: &Container, model: &[VariantModel]) -> TokenStream {
    if model.iter().all(|variant| variant.payload.is_none()) {
        return quote!();
    }
    let krate = &container.krate;
    let arms = model.iter().map(|variant| {
        let ident = variant.ident;
        let name = &variant.wire_name;
        let ty = variant.payload.expect("a variant with data");
        let checks = field_validation(quote!((*__payload)), name, ty, &variant.options);
        quote! {
            Self::#ident(__payload) => {
                #(#checks)*
                // Autoref specialisation: `Validate` if the payload has it, else nothing.
                struct __Payload<'a, T>(&'a T);
                trait __WithValidate {
                    fn __validate(&self) -> ::core::result::Result<(), #krate::domain::ValidationErrors>;
                }
                impl<T: #krate::domain::Validate> __WithValidate for __Payload<'_, T> {
                    fn __validate(&self) -> ::core::result::Result<(), #krate::domain::ValidationErrors> {
                        #krate::domain::Validate::validate(self.0)
                    }
                }
                trait __WithoutValidate {
                    fn __validate(&self) -> ::core::result::Result<(), #krate::domain::ValidationErrors>;
                }
                impl<T> __WithoutValidate for &__Payload<'_, T> {
                    fn __validate(&self) -> ::core::result::Result<(), #krate::domain::ValidationErrors> {
                        Ok(())
                    }
                }
                if let Err(__nested) = (&__Payload(__payload)).__validate() {
                    for __issue in __nested.issues() {
                        match &__issue.field {
                            Some(__field) => __errors.push_field(
                                format!("{}.{}", #name, __field),
                                __issue.message.clone(),
                            ),
                            None => __errors.push_field(#name, __issue.message.clone()),
                        }
                    }
                }
            }
        }
    });
    quote! {
        match self {
            #(#arms)*
        }
    }
}

/// A unit enum is a string schema listing its names; an enum with data is a `oneOf`
/// of single-property objects, as serde writes it.
fn enum_schema(container: &Container, model: &[VariantModel], unit: bool) -> TokenStream {
    let (title, description) = schema_header(container);
    if unit {
        let names = model.iter().map(|variant| &variant.wire_name);
        return schema_impls(
            container,
            quote! {
                ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::Object(
                    ::utoipa::openapi::ObjectBuilder::new()
                        .schema_type(::utoipa::openapi::schema::Type::String)
                        .title(Some(#title))
                        .description(#description)
                        .enum_values(Some([#(#names),*]))
                        .build(),
                ))
            },
        );
    }
    let items = model.iter().map(|variant| {
        let name = &variant.wire_name;
        let ty = variant.payload.expect("a variant with data");
        let property = field_schema(name, ty, &variant.options);
        quote! {
            .item({
                let mut __object = ::utoipa::openapi::ObjectBuilder::new()
                    .schema_type(::utoipa::openapi::schema::Type::Object);
                #property
                __object.required(#name).build()
            })
        }
    });
    schema_impls(
        container,
        quote! {
            ::utoipa::openapi::RefOr::T(::utoipa::openapi::schema::Schema::OneOf(
                ::utoipa::openapi::schema::OneOfBuilder::new()
                    .title(Some(#title))
                    .description(#description)
                    #(#items)*
                    .build(),
            ))
        },
    )
}

// ---------------------------------------------------------------------------------
// Protobuf
// ---------------------------------------------------------------------------------

/// The largest field number protobuf allows.
const MAX_FIELD_NUMBER: u64 = 536_870_911;
/// Field numbers protobuf reserves for its implementations.
const IMPLEMENTATION_RESERVED: std::ops::RangeInclusive<u64> = 19_000..=19_999;

/// How a field's type is laid out on the wire.
enum Shape<'a> {
    Singular(&'a Type),
    Optional(&'a Type),
    Repeated(&'a Type),
    Map(&'a Type, &'a Type),
}

fn shape(ty: &Type) -> Shape<'_> {
    let Some((ident, args)) = generic_args(ty) else {
        return Shape::Singular(ty);
    };
    match (ident.to_string().as_str(), args.as_slice()) {
        ("Option", [inner]) => Shape::Optional(inner),
        // `Vec<u8>` is `bytes`, not a repeated field of bytes.
        ("Vec", [inner]) if !is_u8(inner) => Shape::Repeated(inner),
        ("HashMap" | "BTreeMap", [key, value, ..]) => Shape::Map(key, value),
        _ => Shape::Singular(ty),
    }
}

fn generic_args(ty: &Type) -> Option<(&syn::Ident, Vec<&Type>)> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    let types = args
        .args
        .iter()
        .filter_map(|arg| match arg {
            syn::GenericArgument::Type(inner) => Some(inner),
            _ => None,
        })
        .collect();
    Some((&segment.ident, types))
}

fn is_u8(ty: &Type) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none() && path.path.is_ident("u8"))
}

fn is_proto_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn screaming_snake(name: &str) -> String {
    stringcase::snake_case(name).to_uppercase()
}

/// The checks every protobuf type shares: no generics, and no serde option the
/// contract cannot express.
fn proto_container_checks(
    container: &Container,
    errors: &mut darling::error::Accumulator,
    unsupported_ok: &[&str],
) {
    let ident = &container.input.ident;
    if !container.input.generics.params.is_empty() {
        errors.push(
            darling::Error::custom(
                "with protobuf, a Dto cannot be generic: each message needs one name in the \
                 contract",
            )
            .with_span(&container.input.generics),
        );
    }
    if container.serde.rename_all_asymmetric {
        errors.push(
            darling::Error::custom(
                "with protobuf, `rename_all` must name fields the same way in both directions: \
                 one json_name describes both",
            )
            .with_span(ident),
        );
    }
    for (name, span) in &container.serde.unsupported {
        if unsupported_ok.contains(&name.as_str()) {
            continue;
        }
        errors.push(unsupported_serde(name, *span));
    }
}

fn unsupported_serde(name: &str, span: Span) -> darling::Error {
    darling::Error::custom(format!(
        "with protobuf, `#[serde({name})]` is not supported: the .proto could not describe \
         the JSON it produces. Supported serde options: {}",
        serde_attrs::SUPPORTED_SUMMARY
    ))
    .with_span(&span)
}

fn proto_member_checks(
    what: &str,
    ident: &syn::Ident,
    serde: &SerdeField,
    errors: &mut darling::error::Accumulator,
) {
    if serde.rename_asymmetric {
        errors.push(
            darling::Error::custom(format!(
                "with protobuf, `rename` must name the {what} the same way in both directions: \
                 one json_name describes both"
            ))
            .with_span(ident),
        );
    }
    for (name, span) in &serde.unsupported {
        errors.push(unsupported_serde(name, *span));
    }
}

/// The proto3 JSON helper a field of this type needs: serde writes bytes as an array of
/// numbers where proto3 JSON has base64, and reads 64-bit integers only as numbers where
/// proto3 JSON writes strings.
fn json_helper_needed(ty: &Type) -> Option<JsonHelper> {
    let leaf = match shape(ty) {
        Shape::Singular(leaf) | Shape::Optional(leaf) | Shape::Repeated(leaf) => leaf,
        Shape::Map(_, value) => value,
    };
    if let Some((ident, args)) = generic_args(leaf)
        && ident == "Vec"
        && matches!(args.as_slice(), [inner] if is_u8(inner))
    {
        return Some(JsonHelper::Bytes);
    }
    let Type::Path(path) = leaf else { return None };
    let last = path.path.segments.last()?;
    if !last.arguments.is_empty() {
        return None;
    }
    match last.ident.to_string().as_str() {
        "Bytes" => Some(JsonHelper::Bytes),
        "i64" | "u64" if path.path.segments.len() == 1 => Some(JsonHelper::Int64),
        _ => None,
    }
}

/// Under protobuf, a bytes or 64-bit field carries jenny's JSON helper, and nothing else
/// does, so that serde's JSON stays the contract's JSON.
fn json_helper_checks(
    ident: &syn::Ident,
    ty: Option<&Type>,
    serde: &SerdeField,
    has_default: bool,
    errors: &mut darling::error::Accumulator,
) {
    let needed = ty.and_then(json_helper_needed);
    match (needed, serde.json_helper) {
        (Some(needed), None) => errors.push(
            darling::Error::custom(format!(
                "with protobuf, `{ident}` needs `#[serde(with = \"{}\")]`: {}",
                needed.path(),
                match needed {
                    JsonHelper::Bytes => {
                        "serde writes bytes as an array of numbers, proto3 JSON as base64"
                    }
                    JsonHelper::Int64 => {
                        "proto3 JSON may write a 64-bit integer as a string, which serde alone \
                         does not read"
                    }
                }
            ))
            .with_span(ident),
        ),
        (Some(needed), Some((given, span))) if needed != given => errors.push(
            darling::Error::custom(format!(
                "with protobuf, this field needs `{}`, not `{}`",
                needed.path(),
                given.path()
            ))
            .with_span(&span),
        ),
        (None, Some((given, span))) => errors.push(
            darling::Error::custom(format!(
                "`{}` is for {} fields, alone or in an Option, a Vec or a map's values",
                given.path(),
                match given {
                    JsonHelper::Bytes => "`Vec<u8>` and `bytes::Bytes`",
                    JsonHelper::Int64 => "`i64` and `u64`",
                }
            ))
            .with_span(&span),
        ),
        _ => {}
    }
    if let (Some(ty), Some((_, span))) = (ty, serde.json_helper)
        && matches!(shape(ty), Shape::Optional(_))
        && !has_default
    {
        errors.push(
            darling::Error::custom(
                "with `with`, serde no longer reads a missing Option as None, and proto3 \
                     JSON leaves unset fields out: add `default` to this `#[serde(…)]`",
            )
            .with_span(&span),
        );
    }
}

/// Check the `#[dto(tag = n)]` of each member against protobuf's rules and the
/// container's reservations. Returns the numbers, in member order, once all are valid.
fn proto_numbers(
    members: &[(&syn::Ident, &Option<syn::LitInt>)],
    reserved: &Reserved,
    enum_values: bool,
    errors: &mut darling::error::Accumulator,
) -> Vec<u32> {
    let (max, what) = if enum_values {
        (i32::MAX as u64, "an enum value")
    } else {
        (MAX_FIELD_NUMBER, "a field number")
    };
    let mut reserved_numbers = Vec::new();
    for number in &reserved.numbers {
        match number.base10_parse::<u64>() {
            Ok(n) if (1..=max).contains(&n) => reserved_numbers.push(n),
            _ => errors.push(
                darling::Error::custom(format!("not {what} that can be reserved"))
                    .with_span(number),
            ),
        }
    }

    let mut numbers = Vec::new();
    let mut seen: Vec<(u64, &syn::Ident)> = Vec::new();
    for (ident, tag) in members {
        let Some(tag) = tag else {
            errors.push(
                darling::Error::custom(format!(
                    "with protobuf, `{ident}` needs `#[dto(tag = n)]`: {what} is the contract's \
                     compatibility promise, so it is never derived from the declaration order"
                ))
                .with_span(*ident),
            );
            continue;
        };
        let n = match tag.base10_parse::<u64>() {
            Ok(0) => {
                errors.push(
                    darling::Error::custom(if enum_values {
                        "0 is the enum's _UNSPECIFIED value; tags start at 1"
                    } else {
                        "field numbers start at 1"
                    })
                    .with_span(tag),
                );
                continue;
            }
            Ok(n) if n > max => {
                errors.push(
                    darling::Error::custom(format!("{what} is at most {max}")).with_span(tag),
                );
                continue;
            }
            Ok(n) if !enum_values && IMPLEMENTATION_RESERVED.contains(&n) => {
                errors.push(
                    darling::Error::custom(
                        "field numbers 19000 to 19999 are reserved for protobuf implementations",
                    )
                    .with_span(tag),
                );
                continue;
            }
            Ok(n) => n,
            Err(_) => {
                errors.push(darling::Error::custom(format!("not {what}")).with_span(tag));
                continue;
            }
        };
        if let Some((_, other)) = seen.iter().find(|(m, _)| *m == n) {
            errors.push(
                darling::Error::custom(format!("tag {n} is already used by `{other}`"))
                    .with_span(tag),
            );
            continue;
        }
        if reserved_numbers.contains(&n) {
            errors.push(
                darling::Error::custom(format!(
                    "tag {n} is reserved by `#[dto(reserved(…))]`: it belonged to a removed \
                     {} and must not be reused",
                    if enum_values { "value" } else { "field" }
                ))
                .with_span(tag),
            );
            continue;
        }
        seen.push((n, ident));
        numbers.push(n as u32);
    }
    numbers
}

fn reserved_tokens(reserved: &Reserved) -> (Vec<u32>, Vec<String>) {
    let numbers = reserved
        .numbers
        .iter()
        .filter_map(|n| n.base10_parse::<u32>().ok())
        .collect();
    let names = reserved.names.iter().map(syn::LitStr::value).collect();
    (numbers, names)
}

fn check_reserved_names(
    reserved: &Reserved,
    names: &[(&syn::Ident, String)],
    errors: &mut darling::error::Accumulator,
) {
    for (ident, name) in names {
        if reserved
            .names
            .iter()
            .any(|reserved| &reserved.value() == name)
        {
            errors.push(
                darling::Error::custom(format!(
                    "the name `{name}` is reserved by `#[dto(reserved(…))]` and must not be reused"
                ))
                .with_span(*ident),
            );
        }
    }
}

/// `prost::Message` and `ProtoValue` for a type whose `ProtoMessage` impl is emitted
/// beside them.
fn message_impls(container: &Container, encode: TokenStream, len: TokenStream) -> TokenStream {
    let ident = &container.input.ident;
    let krate = &container.krate;
    quote! {
        #[automatically_derived]
        impl __p::prost::Message for #ident {
            fn encode_raw(&self, buf: &mut impl __p::BufMut) {
                #encode
            }

            fn merge_field(
                &mut self,
                tag: u32,
                wire_type: __p::WireType,
                buf: &mut impl __p::Buf,
                ctx: __p::DecodeContext,
            ) -> ::core::result::Result<(), __p::DecodeError> {
                let mut __seen = 0;
                <Self as #krate::proto::ProtoMessage>::__merge_field(
                    self, tag, wire_type, buf, ctx, &mut __seen,
                )
            }

            fn encoded_len(&self) -> usize {
                #len
            }

            fn clear(&mut self) {
                *self = ::core::default::Default::default();
            }

            fn merge(
                &mut self,
                buf: impl __p::Buf,
            ) -> ::core::result::Result<(), __p::DecodeError> {
                __p::merge_top(self, buf)
            }

            fn merge_length_delimited(
                &mut self,
                buf: impl __p::Buf,
            ) -> ::core::result::Result<(), __p::DecodeError> {
                __p::merge_top_delimited(self, buf)
            }
        }

        #[automatically_derived]
        impl __p::ProtoValue for #ident {
            const TYPE: #krate::proto::FieldType = #krate::proto::FieldType::Message(
                <Self as #krate::proto::ProtoMessage>::descriptor,
            );
            const REQUIRED: bool = true;

            fn encode_value(&self, tag: u32, buf: &mut impl __p::BufMut) {
                __p::message_encode(self, tag, buf);
            }

            fn encoded_len_value(&self, tag: u32) -> usize {
                __p::message_encoded_len(self, tag)
            }

            fn decode_value(
                wire_type: __p::WireType,
                buf: &mut impl __p::Buf,
                ctx: __p::DecodeContext,
            ) -> ::core::result::Result<Self, __p::DecodeError> {
                __p::message_decode(wire_type, buf, ctx)
            }

            fn merge_value(
                &mut self,
                wire_type: __p::WireType,
                buf: &mut impl __p::Buf,
                ctx: __p::DecodeContext,
            ) -> ::core::result::Result<(), __p::DecodeError> {
                __p::merge_message(wire_type, self, buf, ctx)
            }

            fn absent() -> ::core::result::Result<Self, __p::DecodeError> {
                Ok(::core::default::Default::default())
            }
        }
    }
}

fn doc_tokens(doc: &[String]) -> TokenStream {
    quote!(&[#(#doc),*])
}

fn proto_struct(container: &Container, model: &[FieldModel]) -> darling::Result<TokenStream> {
    let ident = &container.input.ident;
    let krate = &container.krate;
    let message_name = ident.to_string();
    let mut errors = darling::Error::accumulator();
    proto_container_checks(container, &mut errors, &[]);

    let fields: Vec<&FieldModel> = model.iter().filter(|field| !field.serde.skip).collect();
    for field in &fields {
        proto_member_checks("field", field.ident, &field.serde, &mut errors);
        json_helper_checks(
            field.ident,
            Some(field.ty),
            &field.serde,
            field.serde.default || container.serde.default,
            &mut errors,
        );
    }
    let members: Vec<_> = fields
        .iter()
        .map(|field| (field.ident, &field.options.tag))
        .collect();
    let numbers = proto_numbers(&members, &container.options.reserved, false, &mut errors);
    let names: Vec<_> = fields
        .iter()
        .map(|field| (field.ident, field.ident.unraw().to_string()))
        .collect();
    check_reserved_names(&container.options.reserved, &names, &mut errors);
    errors.finish()?;

    let mut descriptors = Vec::new();
    let mut encodes = Vec::new();
    let mut lens = Vec::new();
    let mut arms = Vec::new();
    let mut finishes = Vec::new();
    let mut assertions = Vec::new();
    let mut required_bit = 0u32;

    for (field, number) in fields.iter().zip(&numbers) {
        let name = field.ident;
        let proto_name = name.unraw().to_string();
        let json_name = &field.wire_name;
        let doc = doc_tokens(&field.doc);
        let context = quote!(.map_err(|mut __error| {
            __error.push(#message_name, #proto_name);
            __error
        }));
        let (label, ty_tokens) = match shape(field.ty) {
            Shape::Singular(ty) => {
                assertions.push(quote_spanned!(ty.span()=> __p::assert_value::<#ty>();));
                encodes.push(quote!(__p::singular_encode(&self.#name, #number, buf);));
                lens.push(quote!(__p::singular_encoded_len(&self.#name, #number)));
                let optional_on_the_wire = field.serde.default || container.serde.default;
                if optional_on_the_wire {
                    arms.push(quote! {
                        #number => __p::ProtoValue::merge_value(&mut self.#name, wire_type, buf, ctx)#context,
                    });
                } else {
                    if required_bit == 64 {
                        return Err(darling::Error::custom(
                            "with protobuf, a Dto has at most 64 singular fields that are not an \
                             Option and have no serde default; make the rest Options, or \
                             give them `#[serde(default)]`",
                        )
                        .with_span(name));
                    }
                    let bit = 1u64 << required_bit;
                    required_bit += 1;
                    arms.push(quote! {
                        #number => {
                            *seen |= #bit;
                            __p::ProtoValue::merge_value(&mut self.#name, wire_type, buf, ctx)#context
                        }
                    });
                    finishes.push(quote! {
                        if <#ty as __p::ProtoValue>::REQUIRED && seen & #bit == 0 {
                            return Err(__p::missing_field(#message_name, #proto_name));
                        }
                    });
                }
                (quote!(Singular), quote!(<#ty as __p::ProtoValue>::TYPE))
            }
            Shape::Optional(ty) => {
                assertions.push(quote_spanned!(ty.span()=> __p::assert_value::<#ty>();));
                encodes.push(quote!(__p::optional_encode(&self.#name, #number, buf);));
                lens.push(quote!(__p::optional_encoded_len(&self.#name, #number)));
                arms.push(quote! {
                    #number => __p::optional_merge(&mut self.#name, wire_type, buf, ctx)#context,
                });
                (quote!(Optional), quote!(<#ty as __p::ProtoValue>::TYPE))
            }
            Shape::Repeated(ty) => {
                assertions.push(quote_spanned!(ty.span()=> __p::assert_value::<#ty>();));
                encodes.push(quote!(
                    <#ty as __p::ProtoValue>::encode_repeated(&self.#name, #number, buf);
                ));
                lens.push(quote!(
                    <#ty as __p::ProtoValue>::encoded_len_repeated(&self.#name, #number)
                ));
                arms.push(quote! {
                    #number => <#ty as __p::ProtoValue>::merge_repeated(
                        &mut self.#name, wire_type, buf, ctx,
                    )#context,
                });
                (quote!(Repeated), quote!(<#ty as __p::ProtoValue>::TYPE))
            }
            Shape::Map(key, value) => {
                assertions.push(quote_spanned!(key.span()=> __p::assert_map_key::<#key>();));
                assertions.push(quote_spanned!(value.span()=> __p::assert_value::<#value>();));
                encodes.push(quote!(__p::map_encode(&self.#name, #number, buf);));
                lens.push(quote!(__p::map_encoded_len(&self.#name, #number)));
                arms.push(quote! {
                    #number => __p::map_merge(&mut self.#name, wire_type, buf, ctx)#context,
                });
                (
                    quote!(Singular),
                    quote!(#krate::proto::FieldType::Map(
                        &<#key as __p::ProtoValue>::TYPE,
                        &<#value as __p::ProtoValue>::TYPE,
                    )),
                )
            }
        };
        descriptors.push(quote! {
            #krate::proto::FieldDescriptor {
                name: #proto_name,
                json_name: #json_name,
                number: #number,
                label: #krate::proto::Label::#label,
                ty: #ty_tokens,
                doc: #doc,
            }
        });
    }

    let doc = doc_tokens(&doc_lines(&container.input.attrs));
    let (reserved_numbers, reserved_names) = reserved_tokens(&container.options.reserved);
    let message = message_impls(container, quote!(#(#encodes)*), quote!(0 #(+ #lens)*));

    Ok(quote! {
        const _: () = {
            use #krate::proto::__private as __p;

            const _: () = {
                #(#assertions)*
            };

            #[automatically_derived]
            impl #krate::proto::ProtoMessage for #ident {
                fn descriptor() -> &'static #krate::proto::MessageDescriptor {
                    static DESCRIPTOR: #krate::proto::MessageDescriptor =
                        #krate::proto::MessageDescriptor {
                            name: #message_name,
                            doc: #doc,
                            fields: &[#(#descriptors),*],
                            oneof: None,
                            reserved_numbers: &[#(#reserved_numbers),*],
                            reserved_names: &[#(#reserved_names),*],
                        };
                    &DESCRIPTOR
                }

                fn __merge_field(
                    &mut self,
                    tag: u32,
                    wire_type: __p::WireType,
                    buf: &mut impl __p::Buf,
                    ctx: __p::DecodeContext,
                    seen: &mut u64,
                ) -> ::core::result::Result<(), __p::DecodeError> {
                    let _ = &seen;
                    match tag {
                        #(#arms)*
                        _ => __p::skip_field(wire_type, tag, buf, ctx),
                    }
                }

                fn __finish(&self, seen: u64) -> ::core::result::Result<(), __p::DecodeError> {
                    let _ = seen;
                    #(#finishes)*
                    Ok(())
                }
            }

            #message
        };
    })
}

fn proto_enum(container: &Container, model: &[VariantModel]) -> darling::Result<TokenStream> {
    let ident = &container.input.ident;
    let krate = &container.krate;
    let enum_name = ident.to_string();
    let mut errors = darling::Error::accumulator();
    proto_container_checks(container, &mut errors, &["tag", "content", "untagged"]);
    for variant in model {
        proto_member_checks("variant", variant.ident, &variant.serde, &mut errors);
        json_helper_checks(variant.ident, None, &variant.serde, true, &mut errors);
        if !is_proto_identifier(&variant.wire_name) {
            errors.push(
                darling::Error::custom(format!(
                    "with protobuf, `{}` cannot be an enum value's name: it is what serde writes, \
                     so it must be letters, digits and underscores, not starting with a digit",
                    variant.wire_name
                ))
                .with_span(variant.ident),
            );
        }
    }
    let members: Vec<_> = model
        .iter()
        .map(|variant| (variant.ident, &variant.options.tag))
        .collect();
    let numbers = proto_numbers(&members, &container.options.reserved, true, &mut errors);
    let names: Vec<_> = model
        .iter()
        .map(|variant| (variant.ident, variant.wire_name.clone()))
        .collect();
    check_reserved_names(&container.options.reserved, &names, &mut errors);
    errors.finish()?;

    let unspecified = format!("{}_UNSPECIFIED", screaming_snake(&enum_name));
    let numbers: Vec<i32> = numbers.iter().map(|n| *n as i32).collect();
    let variants: Vec<_> = model.iter().map(|variant| variant.ident).collect();
    let values = model.iter().zip(&numbers).map(|(variant, number)| {
        let name = &variant.wire_name;
        let doc = doc_tokens(&variant.doc);
        quote! {
            #krate::proto::EnumValueDescriptor { name: #name, number: #number, doc: #doc }
        }
    });
    let doc = doc_tokens(&doc_lines(&container.input.attrs));
    let (reserved_numbers, reserved_names) = reserved_tokens(&container.options.reserved);

    Ok(quote! {
        const _: () = {
            use #krate::proto::__private as __p;

            #[automatically_derived]
            impl #krate::proto::ProtoEnum for #ident {
                fn descriptor() -> &'static #krate::proto::EnumDescriptor {
                    static DESCRIPTOR: #krate::proto::EnumDescriptor =
                        #krate::proto::EnumDescriptor {
                            name: #enum_name,
                            doc: #doc,
                            unspecified: #unspecified,
                            values: &[#(#values),*],
                            reserved_numbers: &[#(#reserved_numbers),*],
                            reserved_names: &[#(#reserved_names),*],
                        };
                    &DESCRIPTOR
                }

                fn number(&self) -> i32 {
                    match self {
                        #(Self::#variants => #numbers,)*
                    }
                }

                fn from_number(number: i32) -> ::core::option::Option<Self> {
                    match number {
                        #(#numbers => ::core::option::Option::Some(Self::#variants),)*
                        _ => ::core::option::Option::None,
                    }
                }
            }

            #[automatically_derived]
            impl __p::ProtoValue for #ident {
                const TYPE: #krate::proto::FieldType = #krate::proto::FieldType::Enum(
                    <Self as #krate::proto::ProtoEnum>::descriptor,
                );
                const REQUIRED: bool = true;

                fn encode_value(&self, tag: u32, buf: &mut impl __p::BufMut) {
                    __p::enum_encode(self, tag, buf);
                }

                fn encoded_len_value(&self, tag: u32) -> usize {
                    __p::enum_encoded_len(self, tag)
                }

                fn decode_value(
                    wire_type: __p::WireType,
                    buf: &mut impl __p::Buf,
                    ctx: __p::DecodeContext,
                ) -> ::core::result::Result<Self, __p::DecodeError> {
                    __p::enum_decode(wire_type, buf, ctx)
                }

                fn absent() -> ::core::result::Result<Self, __p::DecodeError> {
                    __p::enum_absent()
                }

                fn encode_repeated(values: &[Self], tag: u32, buf: &mut impl __p::BufMut) {
                    __p::enum_encode_repeated(values, tag, buf);
                }

                fn encoded_len_repeated(values: &[Self], tag: u32) -> usize {
                    __p::enum_encoded_len_repeated(values, tag)
                }

                fn merge_repeated(
                    values: &mut ::std::vec::Vec<Self>,
                    wire_type: __p::WireType,
                    buf: &mut impl __p::Buf,
                    ctx: __p::DecodeContext,
                ) -> ::core::result::Result<(), __p::DecodeError> {
                    __p::enum_merge_repeated(values, wire_type, buf, ctx)
                }
            }
        };
    })
}

fn proto_oneof(container: &Container, model: &[VariantModel]) -> darling::Result<TokenStream> {
    let ident = &container.input.ident;
    let krate = &container.krate;
    let message_name = ident.to_string();
    let oneof = stringcase::snake_case(&message_name).to_lowercase();
    let mut errors = darling::Error::accumulator();
    proto_container_checks(container, &mut errors, &["tag", "content", "untagged"]);

    let mut names = Vec::new();
    for variant in model {
        proto_member_checks("variant", variant.ident, &variant.serde, &mut errors);
        json_helper_checks(
            variant.ident,
            variant.payload,
            &variant.serde,
            true,
            &mut errors,
        );
        let ty = variant.payload.expect("a variant with data");
        if !matches!(shape(ty), Shape::Singular(_)) {
            errors.push(
                darling::Error::custom(
                    "with protobuf, a variant holds one value: an Option, a Vec or a map cannot \
                     be a member of a oneof; wrap it in a struct deriving Dto",
                )
                .with_span(ty),
            );
        }
        let name = stringcase::snake_case(&variant.ident.unraw().to_string()).to_lowercase();
        if name == oneof {
            errors.push(
                darling::Error::custom(format!(
                    "with protobuf, the variant's field name `{name}` clashes with the oneof, \
                     which is named after the enum"
                ))
                .with_span(variant.ident),
            );
        }
        if let Some((other, _)) = names.iter().find(|(_, known)| *known == name) {
            errors.push(
                darling::Error::custom(format!(
                    "with protobuf, the variant's field name `{name}` is already `{other}`'s"
                ))
                .with_span(variant.ident),
            );
        }
        names.push((variant.ident, name));
    }
    let members: Vec<_> = model
        .iter()
        .map(|variant| (variant.ident, &variant.options.tag))
        .collect();
    let numbers = proto_numbers(&members, &container.options.reserved, false, &mut errors);
    check_reserved_names(&container.options.reserved, &names, &mut errors);
    errors.finish()?;

    let mut descriptors = Vec::new();
    let mut encodes = Vec::new();
    let mut lens = Vec::new();
    let mut arms = Vec::new();
    let mut assertions = Vec::new();
    for ((variant, number), (_, proto_name)) in model.iter().zip(&numbers).zip(&names) {
        let variant_ident = variant.ident;
        let ty = variant.payload.expect("a variant with data");
        let json_name = &variant.wire_name;
        let doc = doc_tokens(&variant.doc);
        assertions.push(quote_spanned!(ty.span()=> __p::assert_value::<#ty>();));
        descriptors.push(quote! {
            #krate::proto::FieldDescriptor {
                name: #proto_name,
                json_name: #json_name,
                number: #number,
                label: #krate::proto::Label::Singular,
                ty: <#ty as __p::ProtoValue>::TYPE,
                doc: #doc,
            }
        });
        // A oneof member has presence: it is written even when it holds a default.
        encodes.push(quote! {
            Self::#variant_ident(__value) => __p::ProtoValue::encode_value(__value, #number, buf),
        });
        lens.push(quote! {
            Self::#variant_ident(__value) => __p::ProtoValue::encoded_len_value(__value, #number),
        });
        arms.push(quote! {
            #number => {
                *seen |= 1;
                let __result = if let Self::#variant_ident(__value) = self {
                    __p::ProtoValue::merge_value(__value, wire_type, buf, ctx)
                } else {
                    <#ty as __p::ProtoValue>::decode_value(wire_type, buf, ctx).map(|__value| {
                        *self = Self::#variant_ident(__value);
                    })
                };
                __result.map_err(|mut __error| {
                    __error.push(#message_name, #proto_name);
                    __error
                })
            }
        });
    }

    let doc = doc_tokens(&doc_lines(&container.input.attrs));
    let (reserved_numbers, reserved_names) = reserved_tokens(&container.options.reserved);
    let message = message_impls(
        container,
        quote!(match self { #(#encodes)* }),
        quote!(match self { #(#lens)* }),
    );

    Ok(quote! {
        const _: () = {
            use #krate::proto::__private as __p;

            const _: () = {
                #(#assertions)*
            };

            #[automatically_derived]
            impl #krate::proto::ProtoMessage for #ident {
                fn descriptor() -> &'static #krate::proto::MessageDescriptor {
                    static DESCRIPTOR: #krate::proto::MessageDescriptor =
                        #krate::proto::MessageDescriptor {
                            name: #message_name,
                            doc: #doc,
                            fields: &[#(#descriptors),*],
                            oneof: Some(#oneof),
                            reserved_numbers: &[#(#reserved_numbers),*],
                            reserved_names: &[#(#reserved_names),*],
                        };
                    &DESCRIPTOR
                }

                fn __merge_field(
                    &mut self,
                    tag: u32,
                    wire_type: __p::WireType,
                    buf: &mut impl __p::Buf,
                    ctx: __p::DecodeContext,
                    seen: &mut u64,
                ) -> ::core::result::Result<(), __p::DecodeError> {
                    match tag {
                        #(#arms)*
                        _ => __p::skip_field(wire_type, tag, buf, ctx),
                    }
                }

                /// Exactly one variant has to arrive: a oneof with none set has no Rust value.
                fn __finish(&self, seen: u64) -> ::core::result::Result<(), __p::DecodeError> {
                    if seen & 1 == 0 {
                        return Err(__p::missing_field(#message_name, #oneof));
                    }
                    Ok(())
                }
            }

            #message
        };
    })
}

// ---------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------

fn is_option(ty: &Type) -> bool {
    inner_option_type(ty).is_some()
}

/// `Option<T>` -> `T`.
fn inner_option_type(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != format_ident!("Option") {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    args.args.iter().find_map(|arg| match arg {
        syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    })
}

/// The doc comment's lines, without the one space `///` leaves.
fn doc_lines(attrs: &[syn::Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("doc"))
        .filter_map(|attr| match &attr.meta {
            syn::Meta::NameValue(nv) => match &nv.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: Lit::Str(s), ..
                }) => {
                    let line = s.value();
                    Some(
                        line.strip_prefix(' ')
                            .unwrap_or(&line)
                            .trim_end()
                            .to_string(),
                    )
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The type's doc comment, joined, so a description need not be written twice.
fn doc_comment(attrs: &[syn::Attribute]) -> Option<String> {
    let lines: Vec<String> = doc_lines(attrs)
        .into_iter()
        .map(|line| line.trim().to_string())
        .collect();
    (!lines.is_empty()).then(|| lines.join(" ").trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    const PROTOBUF: Features = Features {
        openapi: false,
        protobuf: true,
    };
    const PLAIN: Features = Features {
        openapi: false,
        protobuf: false,
    };

    /// The errors an expansion reports, failed outright or as `compile_error!`s beside
    /// the impls that could still be emitted.
    fn error(input: DeriveInput, features: Features) -> String {
        match expand(&input, features) {
            Ok(tokens) => {
                let text = tokens.to_string();
                assert!(text.contains("compile_error"), "expected an error");
                assert!(text.contains("Validate for"), "validation is still emitted");
                text
            }
            Err(error) => error
                .into_iter()
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    #[test]
    fn without_protobuf_tags_are_optional_and_serde_options_are_ignored() {
        let input: DeriveInput = parse_quote! {
            #[serde(tag = "kind")]
            struct Note {
                #[serde(flatten)]
                title: String,
            }
        };
        expand(&input, PLAIN).unwrap();
    }

    #[test]
    fn every_field_needs_a_tag_in_range_once() {
        let message = error(
            parse_quote! {
                #[dto(reserved(9))]
                struct Note {
                    untagged: String,
                    #[dto(tag = 0)] zero: String,
                    #[dto(tag = 1)] first: String,
                    #[dto(tag = 1)] again: String,
                    #[dto(tag = 536870912)] large: String,
                    #[dto(tag = 19500)] implementation: String,
                    #[dto(tag = 9)] reserved: String,
                }
            },
            PROTOBUF,
        );
        for expected in [
            "`untagged` needs `#[dto(tag = n)]`",
            "field numbers start at 1",
            "tag 1 is already used by `first`",
            "a field number is at most 536870911",
            "19000 to 19999 are reserved",
            "tag 9 is reserved",
        ] {
            assert!(message.contains(expected), "{expected}\nnot in\n{message}");
        }
    }

    #[test]
    fn reserved_names_cannot_be_reused() {
        let message = error(
            parse_quote! {
                #[dto(reserved("title"))]
                struct Note { #[dto(tag = 1)] title: String }
            },
            PROTOBUF,
        );
        assert!(message.contains("`title` is reserved"), "{message}");
    }

    #[test]
    fn serde_options_protobuf_cannot_describe_are_refused() {
        let message = error(
            parse_quote! {
                #[serde(transparent)]
                struct Note {
                    #[dto(tag = 1)] #[serde(flatten)] inner: Inner,
                    #[dto(tag = 2)] #[serde(with = "module")] at: String,
                    #[dto(tag = 3)] #[serde(rename(serialize = "a", deserialize = "b"))] c: String,
                }
            },
            PROTOBUF,
        );
        for expected in [
            "`#[serde(transparent)]` is not supported",
            "`#[serde(flatten)]` is not supported",
            "`#[serde(with)]` is not supported",
            "`rename` must name the field the same way in both directions",
        ] {
            assert!(message.contains(expected), "{expected}\nnot in\n{message}");
        }
    }

    #[test]
    fn supported_serde_options_pass() {
        let input: DeriveInput = parse_quote! {
            #[serde(rename_all = "camelCase", deny_unknown_fields, default)]
            struct Note {
                #[dto(tag = 1)] #[serde(rename = "t", alias = "title")] title: String,
                #[dto(tag = 2)] #[serde(skip_serializing_if = "Option::is_none")] note: Option<String>,
                #[serde(skip)] cache: String,
            }
        };
        expand(&input, PROTOBUF).unwrap();
    }

    #[test]
    fn enums_are_unit_or_newtype_and_externally_tagged() {
        let message = error(
            parse_quote! {
                enum Mixed { A, B(String) }
            },
            PLAIN,
        );
        assert!(
            message.contains("all unit variants, or all hold exactly one"),
            "{message}"
        );

        let message = error(
            parse_quote! {
                #[serde(untagged)]
                enum Shape { Circle(Circle) }
            },
            PLAIN,
        );
        assert!(message.contains("`#[serde(untagged)]`"), "{message}");

        let message = error(
            parse_quote! {
                #[serde(tag = "type")]
                enum Shape { Circle(Circle) }
            },
            PROTOBUF,
        );
        assert!(message.contains("`#[serde(tag)]`"), "{message}");

        let message = error(
            parse_quote!(
                enum Pair {
                    Both(u32, u32),
                }
            ),
            PLAIN,
        );
        assert!(message.contains("exactly one value"), "{message}");
    }

    #[test]
    fn enum_values_start_at_one_and_need_proto_names() {
        let message = error(
            parse_quote! {
                #[serde(rename_all = "kebab-case")]
                enum Status { #[dto(tag = 0)] Open, #[dto(tag = 2)] ToDo }
            },
            PROTOBUF,
        );
        assert!(
            message.contains("0 is the enum's _UNSPECIFIED value"),
            "{message}"
        );
        assert!(
            message.contains("`to-do` cannot be an enum value's name"),
            "{message}"
        );
    }

    #[test]
    fn a_oneof_member_holds_one_value() {
        let message = error(
            parse_quote! {
                enum Choice { #[dto(tag = 1)] Many(Vec<String>), #[dto(tag = 2)] Choice(String) }
            },
            PROTOBUF,
        );
        assert!(
            message.contains("cannot be a member of a oneof"),
            "{message}"
        );
        assert!(message.contains("clashes with the oneof"), "{message}");
    }

    #[test]
    fn bytes_and_64_bit_fields_need_jenny_s_json_helper() {
        let message = error(
            parse_quote! {
                struct Upload {
                    #[dto(tag = 1)] content: Vec<u8>,
                    #[dto(tag = 2)] size: Option<u64>,
                    #[dto(tag = 3)] #[serde(with = "jenny::proto::json::int64")] raw: bytes::Bytes,
                    #[dto(tag = 4)] #[serde(with = "jenny::proto::json::bytes")] name: String,
                    #[dto(tag = 5)] #[serde(with = "jenny::proto::json::int64")] when: Option<i64>,
                    #[dto(tag = 6)] #[serde(with = "jenny::proto::json::bytes")] parts: Vec<Vec<u8>>,
                    #[dto(tag = 7)] #[serde(with = "jenny::proto::json::int64", default)] sizes: std::collections::BTreeMap<String, i64>,
                }
            },
            PROTOBUF,
        );
        for expected in [
            "`content` needs `#[serde(with = \\\"jenny::proto::json::bytes\\\")]`",
            "`size` needs `#[serde(with = \\\"jenny::proto::json::int64\\\")]`",
            "needs `jenny::proto::json::bytes`, not `jenny::proto::json::int64`",
            "is for `Vec<u8>` and `bytes::Bytes` fields",
            "add `default` to this",
        ] {
            assert!(message.contains(expected), "{expected}\nnot in\n{message}");
        }
        assert!(!message.contains("`parts`"), "{message}");
        assert!(!message.contains("`sizes`"), "{message}");
    }

    #[test]
    fn helpers_satisfy_the_rule() {
        let input: DeriveInput = parse_quote! {
            enum Payload {
                #[dto(tag = 1)] #[serde(with = "jenny::proto::json::bytes")] Raw(Vec<u8>),
                #[dto(tag = 2)] #[serde(with = "::jenny_core::proto::json::int64")] Count(u64),
            }
        };
        expand(&input, PROTOBUF).unwrap();
        // Without protobuf, nothing is asked for.
        let input: DeriveInput = parse_quote!(
            struct Plain {
                content: Vec<u8>,
                size: u64,
            }
        );
        expand(&input, PLAIN).unwrap();
    }

    #[test]
    fn generic_messages_are_refused() {
        let message = error(
            parse_quote!(
                struct Page<T> {
                    #[dto(tag = 1)]
                    items: Vec<T>,
                }
            ),
            PROTOBUF,
        );
        assert!(message.contains("cannot be generic"), "{message}");
    }

    #[test]
    fn shapes_follow_the_field_type() {
        assert!(matches!(
            shape(&parse_quote!(Option<u32>)),
            Shape::Optional(_)
        ));
        assert!(matches!(
            shape(&parse_quote!(Vec<String>)),
            Shape::Repeated(_)
        ));
        assert!(matches!(shape(&parse_quote!(Vec<u8>)), Shape::Singular(_)));
        assert!(matches!(
            shape(&parse_quote!(std::collections::HashMap<String, u32>)),
            Shape::Map(_, _)
        ));
        assert!(matches!(
            shape(&parse_quote!(serde_json::Map<String, Value>)),
            Shape::Singular(_)
        ));
    }

    #[test]
    fn doc_lines_keep_their_lines() {
        let attrs: Vec<syn::Attribute> = vec![
            parse_quote!(#[doc = " A note."]),
            parse_quote!(#[doc = ""]),
            parse_quote!(#[doc = "   indented"]),
        ];
        assert_eq!(doc_lines(&attrs), vec!["A note.", "", "  indented"]);
        assert_eq!(doc_comment(&attrs).as_deref(), Some("A note.  indented"));
    }
}
