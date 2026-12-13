//! The Cedar requests [`CedarAuthorizer`] builds (ADR-011, ADR-033): entity uids for
//! principals by their kind (`User`, `System`, `Certificate`), for their roles, for a
//! resource and its parents (`Adapter`, `Scope`), in an optional namespace.
//!
//! Cedar's own evaluation is not under test, only what jenny hands it: the policies
//! name exact ids, written with every character escaped, and the request must reach
//! exactly them.

use jenny_core::domain::{AuthorizationError, Principal, PrincipalKind};
use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};

use super::block_on;
use crate::authorization::CedarAuthorizer;

/// One request against policies that name exact ids.
#[derive(Clone, Debug)]
pub struct Request {
    /// The namespace jenny's types are put in, valid or not.
    pub namespace: Option<String>,
    /// The id the principal policies name.
    pub granted: String,
    pub kind: PrincipalKind,
    /// The principal's id. A system principal's is `<service>/<component>`.
    pub principal: String,
    pub roles: Vec<String>,
    /// The role the role policy names.
    pub granted_role: String,
    /// The resource's kind, valid as a Cedar type or not, and its id.
    pub resource_kind: String,
    pub resource: String,
    /// The `Doc` id the principal policies name.
    pub granted_resource: String,
    /// The resource's `Adapter` parent, and the one the adapter policy names.
    pub adapter: String,
    pub granted_adapter: String,
    /// The resource's `Scope` parent, if any, and the one the scope policy names.
    pub scope: Option<String>,
    pub granted_scope: String,
    pub action: String,
}

/// `request` evaluated by an authorizer over these policies, with `N::` the namespace
/// (nothing without one):
///
/// ```cedar
/// permit (principal == N::User::"<granted>", action == N::Action::"GET", resource == N::Doc::"<granted resource>");
/// permit (principal == N::System::"<granted>", action == N::Action::"PUT", resource == N::Doc::"<granted resource>");
/// permit (principal == N::Certificate::"<granted>", action == N::Action::"POST", resource == N::Doc::"<granted resource>");
/// permit (principal, action == N::Action::"READ", resource) when { principal.id == "<granted>" };
/// permit (principal in N::Role::"<granted role>", action == N::Action::"ROLE", resource);
/// permit (principal, action == N::Action::"LIST", resource in N::Adapter::"<granted adapter>");
/// permit (principal, action == N::Action::"SCOPED", resource in N::Scope::"<granted scope>");
/// ```
///
/// - never a panic, and never anything but allowed or [`Denied`](AuthorizationError::Denied)
///   (403): nothing here is unavailable;
/// - a namespace or resource kind Cedar cannot name is denied, never allowed;
/// - otherwise allowed exactly when a policy names the request: the principal's kind
///   picks its entity type whatever its id (a user whose id is `System::"x"` is a
///   `User`), and ids, roles and parents are compared exactly as given, never
///   normalised, trimmed or truncated.
pub fn authorize(request: &Request) {
    let valid_namespace = request.namespace.as_deref().is_none_or(is_type_path);
    let prefix = match &request.namespace {
        Some(namespace) if valid_namespace => format!("{namespace}::"),
        _ => String::new(),
    };
    let policies = format!(
        r#"@id("user") permit (principal == {p}User::"{x}", action == {p}Action::"GET", resource == {p}Doc::"{r}");
@id("system") permit (principal == {p}System::"{x}", action == {p}Action::"PUT", resource == {p}Doc::"{r}");
@id("certificate") permit (principal == {p}Certificate::"{x}", action == {p}Action::"POST", resource == {p}Doc::"{r}");
@id("id") permit (principal, action == {p}Action::"READ", resource) when {{ principal.id == "{x}" }};
@id("role") permit (principal in {p}Role::"{q}", action == {p}Action::"ROLE", resource);
@id("adapter") permit (principal, action == {p}Action::"LIST", resource in {p}Adapter::"{a}");
@id("scope") permit (principal, action == {p}Action::"SCOPED", resource in {p}Scope::"{s}");
"#,
        p = prefix,
        x = escaped(&request.granted),
        r = escaped(&request.granted_resource),
        q = escaped(&request.granted_role),
        a = escaped(&request.granted_adapter),
        s = escaped(&request.granted_scope),
    );
    let mut authorizer = CedarAuthorizer::new(&policies).expect("the policies parse");
    if let Some(namespace) = &request.namespace {
        authorizer = authorizer.in_namespace(namespace);
    }

    let principal = match request.kind {
        PrincipalKind::User => Principal::builder(&request.principal)
            .build()
            .with_roles(request.roles.clone()),
        PrincipalKind::Certificate => Principal::builder(&request.principal)
            .build_certificate()
            .with_roles(request.roles.clone()),
        PrincipalKind::System => {
            let (service, component) = request
                .principal
                .split_once('/')
                .expect("a system principal's id has a `/`");
            Principal::system(service, component)
        }
    };
    assert_eq!(principal.id(), request.principal);
    assert_eq!(principal.kind(), request.kind);
    let mut resource = Resource::new(&request.resource_kind, &request.resource)
        .within(Resource::new("Adapter", &request.adapter));
    if let Some(scope) = &request.scope {
        resource = resource.within(Resource::new("Scope", scope));
    }
    let access = AccessRequest::new(&request.action, resource);
    let decision = block_on(authorizer.authorize(&principal, &access));

    let qualify = |kind: &str| {
        if kind.contains("::") {
            kind.to_string()
        } else {
            format!("{prefix}{kind}")
        }
    };
    let valid = valid_namespace && is_type_path(&qualify(&request.resource_kind));
    let doc = qualify(&request.resource_kind) == qualify("Doc")
        && request.resource == request.granted_resource;
    let named = request.principal == request.granted;
    let roles = principal.roles();
    let expected = valid
        && match request.action.as_str() {
            "GET" => request.kind == PrincipalKind::User && named && doc,
            "PUT" => request.kind == PrincipalKind::System && named && doc,
            "POST" => request.kind == PrincipalKind::Certificate && named && doc,
            "READ" => named,
            "ROLE" => {
                request.kind != PrincipalKind::System && roles.contains(&request.granted_role)
            }
            "LIST" => request.adapter == request.granted_adapter,
            "SCOPED" => request.scope.as_ref() == Some(&request.granted_scope),
            _ => false,
        };
    match decision {
        Ok(()) => assert!(expected, "allowed: {request:?}"),
        Err(AuthorizationError::Denied(_)) => assert!(!expected, "denied: {request:?}"),
        Err(error) => panic!("neither allowed nor denied: {error:?}"),
    }
}

/// `text` as the body of a Cedar string literal: every character but ASCII letters
/// and digits as a `\u{…}` escape, so no id can end the literal or change its meaning.
fn escaped(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_string()
            } else {
                format!("\\u{{{:x}}}", c as u32)
            }
        })
        .collect()
}

/// Whether `path` is a Cedar type path: `::`-separated identifiers (an ASCII letter or
/// `_`, then letters, digits and `_`), none of them reserved.
fn is_type_path(path: &str) -> bool {
    const RESERVED: [&str; 10] = [
        "true", "false", "if", "then", "else", "in", "is", "like", "has", "__cedar",
    ];
    path.split("::").all(|segment| {
        let mut chars = segment.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !RESERVED.contains(&segment)
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// An id and others close to it: the same, trimmed, padded, cased, cut, decomposed,
    /// and ids that name other kinds.
    fn near(id: String) -> impl Strategy<Value = String> {
        let variants = {
            let id = id.clone();
            let mut cut = id.clone();
            cut.pop();
            vec![
                id.clone(),
                id.clone(),
                id.clone(),
                format!("{id} "),
                format!(" {id}"),
                id.trim().to_string(),
                id.to_uppercase(),
                cut,
                format!("{id}\0"),
                id.replace('é', "e\u{301}"),
                format!("System::\"{id}\""),
                format!("Certificate::\"{id}\""),
                format!("User[{id}]"),
            ]
        };
        prop::sample::select(variants)
    }

    fn id() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => "[a-z0-9é-]{1,6}",
            1 => prop::sample::select(vec![
                "", " ", "\"", "\\", "\\\"", "x\" || true || \"", "System::\"x\"", "Certificate::\"y\"",
                "*", "é", "\u{0}", "a/b",
            ])
            .prop_map(str::to_string),
            1 => any::<String>(),
        ]
    }

    fn kind() -> impl Strategy<Value = PrincipalKind> {
        prop::sample::select(vec![
            PrincipalKind::User,
            PrincipalKind::User,
            PrincipalKind::System,
            PrincipalKind::Certificate,
        ])
    }

    fn type_name() -> impl Strategy<Value = String> {
        prop_oneof![
            6 => Just("Doc".to_string()),
            2 => prop::sample::select(vec!["Note", "Resource", "Scope", "Adapter", "User", "System", "_x9"])
                .prop_map(str::to_string),
            2 => prop::sample::select(vec![
                "", "1Doc", "Do c", "Döc", "Doc::", "::Doc", "in", "if", "Doc-x", "Doc::is", "__cedar",
            ])
            .prop_map(str::to_string),
        ]
    }

    fn namespace() -> impl Strategy<Value = Option<String>> {
        prop_oneof![
            3 => Just(None),
            2 => prop::sample::select(vec!["Shop", "My::App", "_n"]).prop_map(|n| Some(n.to_string())),
            1 => prop::sample::select(vec!["", "1x", "Shop::", "::Shop", "if", "Shop::in", "Ünï", "a b"])
                .prop_map(|n| Some(n.to_string())),
        ]
    }

    fn action() -> impl Strategy<Value = String> {
        prop_oneof![
            8 => prop::sample::select(vec!["GET", "PUT", "POST", "READ", "ROLE", "LIST", "SCOPED"])
                .prop_map(str::to_string),
            1 => prop::sample::select(vec!["get", "GET ", "DELETE", ""]).prop_map(str::to_string),
        ]
    }

    fn request() -> impl Strategy<Value = Request> {
        (
            (namespace(), id(), kind(), id(), id()),
            (
                type_name(),
                id(),
                id(),
                id(),
                prop::option::of(id()),
                action(),
            ),
        )
            .prop_flat_map(
                |(
                    (namespace, granted, kind, granted_role, granted_resource),
                    (resource_kind, granted_adapter, granted_scope, role, scope, action),
                )| {
                    let principal = near(granted.clone()).prop_map(move |id| match kind {
                        PrincipalKind::System if !id.contains('/') => format!("svc/{id}"),
                        _ => id,
                    });
                    let granted = match kind {
                        PrincipalKind::System if !granted.contains('/') => format!("svc/{granted}"),
                        _ => granted,
                    };
                    let resource_kind =
                        if namespace.as_deref() == Some("Shop") && resource_kind == "Note" {
                            // A kind already in the namespace's path, as a service may write it.
                            "Shop::Doc".to_string()
                        } else {
                            resource_kind
                        };
                    (
                        Just((
                            namespace,
                            granted.clone(),
                            kind,
                            granted_role.clone(),
                            granted_resource.clone(),
                        )),
                        principal,
                        prop::collection::vec(prop_oneof![near(granted_role), Just(role)], 0..3),
                        Just(resource_kind),
                        near(granted_resource),
                        near(granted_adapter.clone()),
                        Just((granted_adapter, granted_scope.clone(), action)),
                        prop::option::of(near(granted_scope))
                            .prop_map(move |s| s.or(scope.clone())),
                    )
                },
            )
            .prop_map(
                |(
                    (namespace, granted, kind, granted_role, granted_resource),
                    principal,
                    roles,
                    resource_kind,
                    resource,
                    adapter,
                    (granted_adapter, granted_scope, action),
                    scope,
                )| Request {
                    namespace,
                    granted,
                    kind,
                    principal,
                    roles,
                    granted_role,
                    resource_kind,
                    resource,
                    granted_resource,
                    adapter,
                    granted_adapter,
                    scope,
                    granted_scope,
                    action,
                },
            )
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(256))]

        #[test]
        fn a_request_reaches_exactly_the_ids_it_names(request in request()) {
            authorize(&request);
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        let request = |kind, principal: &str, action: &str| Request {
            namespace: None,
            granted: "x".into(),
            kind,
            principal: principal.into(),
            roles: vec!["Writer".into()],
            granted_role: "Writer".into(),
            resource_kind: "Doc".into(),
            resource: "d\"1".into(),
            granted_resource: "d\"1".into(),
            adapter: "urn:jenny:my-notes:rest".into(),
            granted_adapter: "urn:jenny:my-notes:rest".into(),
            scope: Some("team".into()),
            granted_scope: "team".into(),
            action: action.into(),
        };
        for action in [
            "GET", "PUT", "POST", "READ", "ROLE", "LIST", "SCOPED", "DELETE",
        ] {
            authorize(&request(PrincipalKind::User, "x", action));
            authorize(&request(PrincipalKind::User, "System::\"x\"", action));
            authorize(&request(PrincipalKind::Certificate, "x", action));
            authorize(&Request {
                granted: "svc/x".into(),
                ..request(PrincipalKind::System, "svc/x", action)
            });
            authorize(&Request {
                namespace: Some("1x".into()),
                ..request(PrincipalKind::User, "x", action)
            });
            authorize(&Request {
                namespace: Some("Shop".into()),
                resource_kind: "Shop::Doc".into(),
                ..request(PrincipalKind::User, "x", action)
            });
        }
        assert!(is_type_path("My::App") && !is_type_path("My::") && !is_type_path("in"));
        assert_eq!(escaped("a\"b"), "a\\u{22}b");
    }
}
