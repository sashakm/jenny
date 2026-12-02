//! `#[derive(Aggregate)]` and `#[derive(DomainEvent)]` — the two one-method traits a
//! domain module implements for every aggregate and event.

use darling::util::Flag;
use darling::{FromDeriveInput, FromField};
use proc_macro2::TokenStream;
use quote::quote;
use syn::{DeriveInput, parse_macro_input};

#[derive(FromField)]
#[darling(attributes(aggregate))]
struct AggregateField {
    ident: Option<syn::Ident>,
    ty: syn::Type,
    /// This field is the identity.
    id: Flag,
}

#[derive(FromDeriveInput)]
#[darling(attributes(aggregate), supports(struct_named))]
struct AggregateInput {
    ident: syn::Ident,
    generics: syn::Generics,
    data: darling::ast::Data<(), AggregateField>,
    /// `Aggregate::KIND`. Defaults to the type name in snake case.
    #[darling(default)]
    kind: Option<String>,
    /// The field `Aggregate::scopes` reads.
    #[darling(default)]
    scopes: Option<syn::Ident>,
    /// Path to the jenny facade.
    #[darling(default)]
    krate: Option<syn::Path>,
}

pub(crate) fn derive_aggregate_impl(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match AggregateInput::from_derive_input(&input).and_then(|parsed| expand_aggregate(&parsed)) {
        Ok(tokens) => tokens.into(),
        Err(e) => e.write_errors().into(),
    }
}

fn expand_aggregate(input: &AggregateInput) -> darling::Result<TokenStream> {
    let fields = input
        .data
        .as_ref()
        .take_struct()
        .expect("darling enforces struct_named")
        .fields;

    let marked: Vec<&AggregateField> = fields
        .iter()
        .copied()
        .filter(|f| f.id.is_present())
        .collect();
    let id = match marked.as_slice() {
        [one] => *one,
        [] => fields
            .iter()
            .copied()
            .find(|f| f.ident.as_ref().is_some_and(|ident| ident == "id"))
            .ok_or_else(|| {
                darling::Error::custom(
                    "no identity: name a field `id`, or mark one with #[aggregate(id)]",
                )
                .with_span(&input.ident)
            })?,
        [_, second, ..] => {
            return Err(darling::Error::custom("only one field can be the identity")
                .with_span(&second.ident));
        }
    };

    let ident = &input.ident;
    let id_field = id.ident.as_ref().expect("named fields have names");
    let id_type = &id.ty;
    let kind = input
        .kind
        .clone()
        .unwrap_or_else(|| stringcase::snake_case(&ident.to_string()).to_lowercase());
    let krate = krate(&input.krate);
    let field_names = fields.iter().filter_map(|f| f.ident.as_ref());
    let scopes = scopes_method(&krate, input.scopes.as_ref(), field_names, "aggregate")?;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();

    Ok(quote! {
        impl #impl_generics #krate::domain::Aggregate for #ident #type_generics #where_clause {
            type Id = #id_type;
            const KIND: &'static str = #kind;

            fn id(&self) -> Self::Id {
                ::core::clone::Clone::clone(&self.#id_field)
            }

            #scopes
        }
    })
}

/// `fn scopes`, reading `field`, which must be one of `fields`.
fn scopes_method<'a>(
    krate: &syn::Path,
    field: Option<&syn::Ident>,
    fields: impl Iterator<Item = &'a syn::Ident> + Clone,
    attribute: &str,
) -> darling::Result<TokenStream> {
    let Some(field) = field else {
        return Ok(TokenStream::new());
    };
    check_field(field, fields, attribute, "scopes")?;
    // Spanned on the option's value, so a field of the wrong type is reported there.
    let list = quote::quote_spanned! {field.span()=>
        #krate::domain::scope::ScopeList::scope_list(&self.#field)
    };
    Ok(quote! {
        fn scopes(&self) -> ::std::vec::Vec<#krate::domain::ScopeId> {
            #list
        }
    })
}

/// An error on `field` unless it is one of `fields`.
fn check_field<'a>(
    field: &syn::Ident,
    fields: impl Iterator<Item = &'a syn::Ident> + Clone,
    attribute: &str,
    option: &str,
) -> darling::Result<()> {
    if fields.clone().any(|known| known == field) {
        return Ok(());
    }
    let known = fields.map(|f| format!("`{f}`")).collect::<Vec<_>>();
    let hint = if known.is_empty() {
        format!(
            "it has no named fields (on an enum, implement `{option}` by hand, matching each \
             variant)"
        )
    } else {
        format!("its fields are {}", known.join(", "))
    };
    Err(darling::Error::custom(format!(
        "#[{attribute}({option} = {field})] names no field of this type: {hint}"
    ))
    .with_span(field))
}

#[derive(FromField)]
struct EventField {
    ident: Option<syn::Ident>,
}

#[derive(FromDeriveInput)]
#[darling(attributes(event), supports(struct_any, enum_any))]
struct EventInput {
    ident: syn::Ident,
    generics: syn::Generics,
    data: darling::ast::Data<darling::util::Ignored, EventField>,
    /// `DomainEvent::name`. Defaults to the type name's words, dotted: `NoteCreated`
    /// becomes `note.created`.
    #[darling(default)]
    name: Option<String>,
    /// The field `DomainEvent::resource` reads, through `to_string()`.
    #[darling(default)]
    resource: Option<syn::Ident>,
    /// The field `DomainEvent::scopes` reads.
    #[darling(default)]
    scopes: Option<syn::Ident>,
    #[darling(default)]
    krate: Option<syn::Path>,
}

pub(crate) fn derive_domain_event_impl(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match EventInput::from_derive_input(&input).and_then(|parsed| expand_event(&parsed)) {
        Ok(tokens) => tokens.into(),
        Err(e) => e.write_errors().into(),
    }
}

fn expand_event(input: &EventInput) -> darling::Result<TokenStream> {
    let ident = &input.ident;
    let name = input
        .name
        .clone()
        .unwrap_or_else(|| event_name(&ident.to_string()));
    let krate = krate(&input.krate);
    // An enum has no fields to name: every option names one of a struct's.
    let fields: Vec<&syn::Ident> = match &input.data {
        darling::ast::Data::Struct(fields) => {
            fields.iter().filter_map(|f| f.ident.as_ref()).collect()
        }
        darling::ast::Data::Enum(_) => Vec::new(),
    };
    let resource = match &input.resource {
        Some(field) => {
            check_field(field, fields.iter().copied(), "event", "resource")?;
            // Spanned on the option's value, so a field without `Display` is reported there.
            let text = quote::quote_spanned! {field.span()=>
                ::std::string::ToString::to_string(&self.#field)
            };
            quote! {
                fn resource(&self) -> ::core::option::Option<::std::string::String> {
                    ::core::option::Option::Some(#text)
                }
            }
        }
        None => TokenStream::new(),
    };
    let scopes = scopes_method(
        &krate,
        input.scopes.as_ref(),
        fields.iter().copied(),
        "event",
    )?;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();

    Ok(quote! {
        impl #impl_generics #krate::domain::DomainEvent for #ident #type_generics #where_clause {
            fn name(&self) -> &str {
                #name
            }

            #resource

            #scopes
        }
    })
}

/// `NoteCreated` → `note.created`.
fn event_name(type_name: &str) -> String {
    stringcase::snake_case(type_name)
        .to_lowercase()
        .replace('_', ".")
}

fn krate(path: &Option<syn::Path>) -> syn::Path {
    path.clone().unwrap_or_else(|| syn::parse_quote!(::jenny))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names_are_the_dotted_words_of_the_type() {
        assert_eq!(event_name("NoteCreated"), "note.created");
        assert_eq!(event_name("OrderLineAdded"), "order.line.added");
    }
}
