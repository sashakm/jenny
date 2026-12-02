//! What `#[serde(...)]` says about a DTO's wire format, so that a derived schema,
//! validation messages and protobuf `json_name`s name fields the way clients send them.
//!
//! The deserialising side decides names: a DTO is what arrives. Under `protobuf` the
//! serialising side must agree with it, because one `json_name` describes both, and
//! every option is checked against what the contract can express: anything that is
//! not is recorded in `unsupported`, for the derive to refuse.

use proc_macro2::Span;
use syn::meta::ParseNestedMeta;
use syn::spanned::Spanned;
use syn::{Attribute, LitStr, Token};

/// Container options protobuf can express: they change no field's shape or name, or
/// change names in a way `json_name` records.
const CONTAINER_SUPPORTED: &[&str] = &[
    "rename_all",
    "default",
    "deny_unknown_fields",
    "bound",
    "crate",
    "expecting",
    "rename",
];

/// Field options protobuf can express. `skip_serializing_if` only leaves a value out of
/// JSON, which a proto3 JSON reader takes as the default; `alias` only adds names that
/// serde also accepts.
const FIELD_SUPPORTED: &[&str] = &[
    "rename",
    "default",
    "skip",
    "skip_serializing_if",
    "alias",
    "bound",
    "borrow",
];

/// Variant options protobuf can express.
const VARIANT_SUPPORTED: &[&str] = &["rename", "alias", "bound"];

/// The serde options the protobuf mapping understands, for the derive's documentation
/// and error messages.
pub(crate) const SUPPORTED_SUMMARY: &str = "on the container `rename_all`, `default`, \
     `deny_unknown_fields`, `rename`, `bound`, `crate`, `expecting`; on fields `rename`, \
     `default` (without a path), `skip`, `skip_serializing_if`, `alias`, `bound`, `borrow`, and \
     `with` naming `jenny::proto::json::bytes` or `int64`; on variants `rename`, `alias`, \
     `bound` and the same `with`";

/// Container-level serde options.
#[derive(Default)]
pub(crate) struct SerdeContainer {
    pub(crate) rename_all: Option<String>,
    /// `rename_all` names one way on the way in and another on the way out.
    pub(crate) rename_all_asymmetric: bool,
    /// `#[serde(default)]` on the struct: every field may be absent.
    pub(crate) default: bool,
    /// Options protobuf cannot express, with where they were written.
    pub(crate) unsupported: Vec<(String, Span)>,
}

/// Field- or variant-level serde options.
#[derive(Default)]
pub(crate) struct SerdeField {
    pub(crate) rename: Option<String>,
    /// `rename` names one way on the way in and another on the way out.
    pub(crate) rename_asymmetric: bool,
    /// The field may be absent from the input.
    pub(crate) default: bool,
    /// The field is never read from the input.
    pub(crate) skip: bool,
    /// Options protobuf cannot express, with where they were written.
    pub(crate) unsupported: Vec<(String, Span)>,
    /// `with = "…::proto::json::bytes"` or `"…::proto::json::int64"`: the one `with`
    /// protobuf allows, naming jenny's proto3 JSON helper for the field.
    pub(crate) json_helper: Option<(JsonHelper, Span)>,
}

/// jenny's serde helpers for the fields whose JSON serde and proto3 write differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JsonHelper {
    Bytes,
    Int64,
}

impl JsonHelper {
    pub(crate) fn path(self) -> &'static str {
        match self {
            JsonHelper::Bytes => "jenny::proto::json::bytes",
            JsonHelper::Int64 => "jenny::proto::json::int64",
        }
    }

    /// Any path ending in `proto::json::bytes` or `proto::json::int64`, so that a crate
    /// on `jenny_core` directly can name it too.
    fn from_path(path: &str) -> Option<Self> {
        let path = path.trim().replace(' ', "");
        if path.ends_with("proto::json::bytes") {
            Some(JsonHelper::Bytes)
        } else if path.ends_with("proto::json::int64") {
            Some(JsonHelper::Int64)
        } else {
            None
        }
    }
}

pub(crate) fn container(attrs: &[Attribute]) -> syn::Result<SerdeContainer> {
    let mut options = SerdeContainer::default();
    for attr in serde_attrs(attrs) {
        attr.parse_nested_meta(|meta| {
            record_unsupported(&meta, CONTAINER_SUPPORTED, &mut options.unsupported);
            if meta.path.is_ident("rename_all") {
                let names = names(&meta)?;
                options.rename_all_asymmetric |= names.asymmetric();
                options.rename_all = names.deserialize.or(options.rename_all.take());
            } else if meta.path.is_ident("default") {
                options.default = true;
                skip(&meta)?;
            } else {
                skip(&meta)?;
            }
            Ok(())
        })?;
    }
    Ok(options)
}

pub(crate) fn field(attrs: &[Attribute]) -> syn::Result<SerdeField> {
    member(attrs, FIELD_SUPPORTED)
}

pub(crate) fn variant(attrs: &[Attribute]) -> syn::Result<SerdeField> {
    member(attrs, VARIANT_SUPPORTED)
}

fn member(attrs: &[Attribute], supported: &[&str]) -> syn::Result<SerdeField> {
    let mut options = SerdeField::default();
    for attr in serde_attrs(attrs) {
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("with") && meta.input.peek(Token![=]) {
                let path = meta.value()?.parse::<LitStr>()?;
                match JsonHelper::from_path(&path.value()) {
                    Some(helper) => options.json_helper = Some((helper, path.span())),
                    None => options.unsupported.push(("with".to_string(), path.span())),
                }
                return Ok(());
            }
            record_unsupported(&meta, supported, &mut options.unsupported);
            if meta.path.is_ident("rename") {
                let names = names(&meta)?;
                options.rename_asymmetric |= names.asymmetric();
                options.rename = names.deserialize.or(options.rename.take());
            } else if meta.path.is_ident("default") {
                options.default = true;
                // `default = "path"`: a missing field takes a value protobuf decoding,
                // which starts from proto3's zero values, would not give it.
                if meta.input.peek(Token![=]) {
                    options
                        .unsupported
                        .push(("default = \"…\"".to_string(), meta.path.span()));
                }
                skip(&meta)?;
            } else if meta.path.is_ident("skip") || meta.path.is_ident("skip_deserializing") {
                options.skip = true;
            } else {
                skip(&meta)?;
            }
            Ok(())
        })?;
    }
    Ok(options)
}

fn record_unsupported(
    meta: &ParseNestedMeta,
    supported: &[&str],
    unsupported: &mut Vec<(String, Span)>,
) {
    let name = meta
        .path
        .get_ident()
        .map(ToString::to_string)
        .unwrap_or_else(|| "?".to_string());
    if !supported.contains(&name.as_str()) {
        unsupported.push((
            name,
            meta.path
                .get_ident()
                .map_or_else(Span::call_site, syn::Ident::span),
        ));
    }
}

fn serde_attrs(attrs: &[Attribute]) -> impl Iterator<Item = &Attribute> {
    attrs.iter().filter(|attr| attr.path().is_ident("serde"))
}

/// The names a `rename` or `rename_all` gives each way.
struct Names {
    serialize: Option<String>,
    deserialize: Option<String>,
}

impl Names {
    fn asymmetric(&self) -> bool {
        self.serialize != self.deserialize
    }
}

/// `name = "x"`, or `name(deserialize = "x", serialize = "y")`.
fn names(meta: &ParseNestedMeta) -> syn::Result<Names> {
    if meta.input.peek(Token![=]) {
        let name = meta.value()?.parse::<LitStr>()?.value();
        return Ok(Names {
            serialize: Some(name.clone()),
            deserialize: Some(name),
        });
    }
    let mut names = Names {
        serialize: None,
        deserialize: None,
    };
    meta.parse_nested_meta(|inner| {
        if inner.path.is_ident("deserialize") {
            names.deserialize = Some(inner.value()?.parse::<LitStr>()?.value());
        } else if inner.path.is_ident("serialize") {
            names.serialize = Some(inner.value()?.parse::<LitStr>()?.value());
        } else {
            skip(&inner)?;
        }
        Ok(())
    })?;
    Ok(names)
}

/// Consume an option this derive has no use for, whatever its shape.
fn skip(meta: &ParseNestedMeta) -> syn::Result<()> {
    if meta.input.peek(Token![=]) {
        meta.value()?.parse::<syn::Expr>()?;
    } else if meta.input.peek(syn::token::Paren) {
        meta.parse_nested_meta(|inner| skip(&inner))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    fn unsupported(options: &[(String, Span)]) -> Vec<&str> {
        options.iter().map(|(name, _)| name.as_str()).collect()
    }

    #[test]
    fn renames_prefer_the_deserialising_name() {
        let parsed =
            field(&[parse_quote!(#[serde(rename(serialize = "out", deserialize = "in"))])])
                .unwrap();
        assert_eq!(parsed.rename.as_deref(), Some("in"));
        assert!(parsed.rename_asymmetric);

        let parsed = field(&[parse_quote!(#[serde(rename = "both")])]).unwrap();
        assert_eq!(parsed.rename.as_deref(), Some("both"));
        assert!(!parsed.rename_asymmetric);

        let parsed = field(&[parse_quote!(#[serde(rename(serialize = "out"))])]).unwrap();
        assert_eq!(parsed.rename, None);
        assert!(parsed.rename_asymmetric);
    }

    #[test]
    fn unrelated_options_of_every_shape_are_skipped() {
        let parsed = field(&[parse_quote!(
            #[serde(alias = "a", default = "fallback", with = "module", flatten, bound(deserialize = "T: X"))]
        )])
        .unwrap();
        assert!(parsed.default);
        assert!(!parsed.skip);
        assert_eq!(parsed.rename, None);
        assert_eq!(
            unsupported(&parsed.unsupported),
            vec!["default = \"…\"", "with", "flatten"]
        );

        let parsed_container = container(&[
            parse_quote!(#[serde(deny_unknown_fields, rename_all = "camelCase")]),
            parse_quote!(#[serde(default)]),
        ])
        .unwrap();
        assert_eq!(parsed_container.rename_all.as_deref(), Some("camelCase"));
        assert!(parsed_container.default);
        assert!(parsed_container.unsupported.is_empty());
    }

    #[test]
    fn jenny_s_json_helpers_are_the_one_with_allowed() {
        let parsed =
            field(&[parse_quote!(#[serde(with = "jenny::proto::json::bytes", default)])]).unwrap();
        assert_eq!(parsed.json_helper.map(|(h, _)| h), Some(JsonHelper::Bytes));
        assert!(parsed.unsupported.is_empty());

        let parsed =
            variant(&[parse_quote!(#[serde(with = "::jenny_core::proto::json::int64")])]).unwrap();
        assert_eq!(parsed.json_helper.map(|(h, _)| h), Some(JsonHelper::Int64));

        let parsed = field(&[parse_quote!(#[serde(with = "chrono::serde::ts_seconds")])]).unwrap();
        assert!(parsed.json_helper.is_none());
        assert_eq!(unsupported(&parsed.unsupported), vec!["with"]);
    }

    #[test]
    fn enum_representations_are_unsupported_on_the_container() {
        let parsed = container(&[
            parse_quote!(#[serde(tag = "type", content = "value")]),
            parse_quote!(#[serde(untagged)]),
        ])
        .unwrap();
        assert_eq!(
            unsupported(&parsed.unsupported),
            vec!["tag", "content", "untagged"]
        );
    }

    #[test]
    fn skipped_fields_are_recognised() {
        assert!(field(&[parse_quote!(#[serde(skip)])]).unwrap().skip);
        assert!(
            field(&[parse_quote!(#[serde(skip_deserializing)])])
                .unwrap()
                .skip
        );
        assert!(
            !field(&[parse_quote!(#[serde(skip_serializing)])])
                .unwrap()
                .skip
        );
        assert_eq!(
            unsupported(
                &field(&[parse_quote!(#[serde(skip_deserializing)])])
                    .unwrap()
                    .unsupported
            ),
            vec!["skip_deserializing"]
        );
    }
}
