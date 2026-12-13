//! The Cedar requests [`CedarAuthorizer`] builds (ADR-011, ADR-033): entity uids for
//! principals by their kind (`User`, `System`, `Certificate`), for their roles, for a
//! resource and its parents (`Adapter`, `Scope`), in an optional namespace.
//!
//! Cedar's own evaluation is not under test, only what jenny hands it: the policies
//! name exact ids, written with every character escaped, and the request must reach
//! exactly them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use jenny_core::domain::policy_link::{Grantee, PolicyLink, PolicyLinkId};
use jenny_core::domain::scope::{Member, Membership, Scope, ScopeId};
use jenny_core::domain::{AuthorizationError, Principal, PrincipalKind};
use jenny_core::memory::Memory;
use jenny_core::port::outbound::{AccessRequest, Authorizer, Resource};
use jenny_core::port::{Store, StorePolicyLinks, StoreScopes};

use super::block_on;
use crate::authorization::{CedarAuthorizer, ScopeSettings};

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
/// - a namespace or resource kind Cedar cannot name is denied, never allowed; a
///   resource that is its own parent (two entities of one uid) may be denied, and is
///   allowed only as below;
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
    let kind_is = |kind: &str| qualify(&request.resource_kind) == qualify(kind);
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
            // `in` is reflexive: an `Adapter` or `Scope` resource is in itself.
            "LIST" => {
                request.adapter == request.granted_adapter
                    || (kind_is("Adapter") && request.resource == request.granted_adapter)
            }
            "SCOPED" => {
                request.scope.as_ref() == Some(&request.granted_scope)
                    || (kind_is("Scope") && request.resource == request.granted_scope)
            }
            _ => false,
        };
    // A resource that is also its own parent gives Cedar two entities of one uid: a
    // request it cannot evaluate, which may only be denied.
    let twice = (kind_is("Adapter") && request.resource == request.adapter)
        || (kind_is("Scope") && request.scope.as_ref() == Some(&request.resource));
    match decision {
        Ok(()) => assert!(expected, "allowed: {request:?}"),
        Err(AuthorizationError::Denied(_)) => {
            assert!(!expected || twice, "denied: {request:?}")
        }
        Err(error) => panic!("neither allowed nor denied: {error:?}"),
    }
}

/// The stored scopes of [`scoped`]: `acme` ⊃ `sales` ⊃ `emea`, `emea` in `partners`
/// too, `sales_` in `sales`, and `Sales`, a root of its own.
pub const SCOPES: [(&str, &[&str]); 6] = [
    ("acme", &[]),
    ("partners", &[]),
    ("Sales", &[]),
    ("sales", &["acme"]),
    ("sales_", &["sales"]),
    ("emea", &["sales", "partners"]),
];

/// A request against stored scopes, memberships and a policy link.
#[derive(Clone, Debug)]
pub struct Scoped {
    pub kind: PrincipalKind,
    /// The principal's id. A system principal's is `<service>/<component>`.
    pub principal: String,
    /// Stored memberships: a member's kind and id, and a stored scope.
    pub memberships: Vec<(PrincipalKind, String, String)>,
    /// A link of the `reader` template, if any.
    pub link: Option<Link>,
    /// The scopes with `open_grants`.
    pub open: Vec<String>,
    /// The resource's `Scope` parents, stored or not, valid scope ids or not.
    pub parents: Vec<String>,
    /// The scope the static policies name.
    pub granted: String,
    pub action: String,
}

/// A policy link: its scope, its resource scope, and the grantee.
#[derive(Clone, Debug)]
pub struct Link {
    pub scope: String,
    pub resource: String,
    pub grantee: Granted,
}

#[derive(Clone, Debug)]
pub enum Granted {
    Member(PrincipalKind, String),
    Scope(String),
}

/// `case` evaluated by an authorizer over [`SCOPES`] (`with_scopes`), the memberships
/// and the link (`with_policy_links`), with these policies:
///
/// ```cedar
/// permit (principal in Scope::"<granted>", action == Action::"MEMBER", resource);
/// permit (principal, action == Action::"WITHIN", resource in Scope::"<granted>");
/// @delegable permit (principal in ?principal, action == Action::"LINKED", resource in ?resource);
/// ```
///
/// - never a panic, and never anything but allowed or denied;
/// - the principal is in a scope exactly when a membership of its kind and id, never
///   another kind's or a near id's, is in that scope or one nested in it;
/// - a resource is in a scope exactly when a parent is that scope or a stored scope
///   nested in it, ids compared exactly;
/// - the link grants exactly by the rules `authorization`'s documentation gives
///   (its scope stored, its resource scope that scope or nested in it, its grantee a
///   member of the scope or nested in it unless the scope has `open_grants`), and only
///   to its grantee, by kind and id, or the members of its grantee scope.
pub fn scoped(case: &Scoped) {
    let parents: BTreeMap<&str, &[&str]> = SCOPES.into_iter().collect();
    let ancestors = |scope: &str| {
        let mut seen = BTreeSet::new();
        let mut next = vec![scope.to_string()];
        while let Some(scope) = next.pop() {
            if let Some(up) = parents.get(scope.as_str()) {
                next.extend(up.iter().map(|s| s.to_string()));
                seen.insert(scope);
            }
        }
        seen
    };
    let member = |kind: PrincipalKind, id: &str| Member::of(&principal(kind, id));
    let mut members: BTreeMap<Member, Vec<&str>> = BTreeMap::new();
    for (kind, id, scope) in &case.memberships {
        if !id.is_empty() {
            members.entry(member(*kind, id)).or_default().push(scope);
        }
    }
    let within = |member: &Member, scope: &str| {
        members
            .get(member)
            .is_some_and(|direct| direct.iter().any(|d| ancestors(d).contains(scope)))
    };

    let policies = format!(
        r#"@id("member") permit (principal in Scope::"{g}", action == Action::"MEMBER", resource);
@id("within") permit (principal, action == Action::"WITHIN", resource in Scope::"{g}");
@id("reader") @delegable permit (principal in ?principal, action == Action::"LINKED", resource in ?resource);
"#,
        g = escaped(&case.granted),
    );
    let principal = principal(case.kind, &case.principal);
    let link = case.link.as_ref().and_then(|link| {
        let grantee = match &link.grantee {
            Granted::Member(_, id) if id.is_empty() => return None,
            Granted::Member(kind, id) => Grantee::Member(member(*kind, id)),
            Granted::Scope(scope) => Grantee::Scope(scope_id(scope)),
        };
        Some((link, grantee))
    });
    let decision = block_on(async {
        let scopes = Arc::new(StoreScopes::new(
            Memory::<Scope>::new(),
            Memory::<Membership>::new(),
        ));
        for (id, up) in SCOPES {
            let scope = up
                .iter()
                .fold(Scope::new(scope_id(id)), |scope, up| {
                    scope.with_parent(scope_id(up))
                })
                .with_open_grants(case.open.iter().any(|open| open == id));
            Store::<Scope>::insert(scopes.as_ref(), scope)
                .await
                .expect("a scope is stored");
        }
        for (member, direct) in &members {
            let mut membership = Membership::new(member.clone());
            for scope in direct {
                membership.join(scope_id(scope));
            }
            Store::<Membership>::insert(scopes.as_ref(), membership)
                .await
                .expect("a membership is stored");
        }
        let links = Arc::new(StorePolicyLinks::new(Memory::<PolicyLink>::new()));
        if let Some((link, grantee)) = &link {
            let link = PolicyLink::new(
                PolicyLinkId::new("link-1").expect("a link id"),
                "reader",
                scope_id(&link.scope),
                scope_id(&link.resource),
                Some(grantee.clone()),
                Member::user("delegate"),
            )
            .expect("a link");
            Store::<PolicyLink>::insert(links.as_ref(), link)
                .await
                .expect("a link is stored");
        }
        let authorizer = CedarAuthorizer::new(&policies)
            .expect("the policies parse")
            .with_scopes(scopes, ScopeSettings::default())
            .expect("scopes attach")
            .with_policy_links(links)
            .expect("links attach");
        authorizer.refresh_scopes().await.expect("the scopes load");
        let resource = case
            .parents
            .iter()
            .fold(Resource::new("Doc", "d"), |resource, scope| {
                resource.within(Resource::new("Scope", scope))
            });
        authorizer
            .authorize(&principal, &AccessRequest::new(&case.action, resource))
            .await
    });

    let me = Member::of(&principal);
    let principal_in = |scope: &str| within(&me, scope);
    let resource_in = |scope: &str| {
        case.parents
            .iter()
            .any(|parent| parent == scope || ancestors(parent).contains(scope))
    };
    let linked = link.as_ref().is_some_and(|(link, grantee)| {
        let open = case.open.contains(&link.scope);
        let applies = parents.contains_key(link.scope.as_str())
            && ancestors(&link.resource).contains(link.scope.as_str())
            && match grantee {
                Grantee::Member(member) => open || within(member, &link.scope),
                Grantee::Scope(scope) => {
                    open || ancestors(scope.as_str()).contains(link.scope.as_str())
                }
            };
        let grants = match grantee {
            Grantee::Member(member) => *member == me,
            Grantee::Scope(scope) => principal_in(scope.as_str()),
        };
        applies && grants && resource_in(&link.resource)
    });
    let expected = match case.action.as_str() {
        "MEMBER" => principal_in(&case.granted),
        "WITHIN" => resource_in(&case.granted),
        "LINKED" => linked,
        _ => false,
    };
    match decision {
        Ok(()) => assert!(expected, "allowed: {case:?}"),
        Err(AuthorizationError::Denied(_)) => assert!(!expected, "denied: {case:?}"),
        Err(error) => panic!("neither allowed nor denied: {error:?}"),
    }
}

/// The principal of `kind` and `id`; a system principal's id is split at its first `/`.
fn principal(kind: PrincipalKind, id: &str) -> Principal {
    match kind {
        PrincipalKind::User => Principal::builder(id).build(),
        PrincipalKind::Certificate => Principal::builder(id).build_certificate(),
        PrincipalKind::System => {
            let (service, component) = id
                .split_once('/')
                .expect("a system principal's id has a `/`");
            Principal::system(service, component)
        }
    }
}

fn scope_id(id: &str) -> ScopeId {
    ScopeId::new(id).expect("a valid scope id")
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
                        // An `Adapter` or `Scope` resource may be the granted one itself.
                        prop_oneof![
                            3 => near(granted_resource),
                            1 => near(granted_adapter.clone()),
                            1 => near(granted_scope.clone()),
                        ],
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

    /// A stored scope, or the valid id of none.
    fn stored() -> impl Strategy<Value = String> {
        prop::sample::select(vec![
            "acme", "partners", "Sales", "sales", "sales_", "emea", "ghost",
        ])
        .prop_map(str::to_string)
    }

    /// A stored scope, one near it, or any string as a resource's scope parent.
    fn parent() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => stored(),
            2 => stored().prop_flat_map(near),
            1 => prop::sample::select(vec!["", "a b", ".sales", "sales.", "acme\"", "*"])
                .prop_map(str::to_string),
            1 => any::<String>(),
        ]
    }

    fn scoped_case() -> impl Strategy<Value = Scoped> {
        // A system principal's id is `<service>/<component>`, neither empty.
        let system = |kind: PrincipalKind, id: String| match (kind, id.split_once('/')) {
            (PrincipalKind::System, Some((service, component)))
                if !service.is_empty() && !component.is_empty() =>
            {
                id
            }
            (PrincipalKind::System, _) => format!("svc/c{id}"),
            _ => id,
        };
        (id(), kind())
            .prop_flat_map(move |(base, kind)| {
                let me = (kind, system(kind, base.clone()));
                // The principal itself, or a member of the same id and another kind, or
                // a near id.
                let person = move || {
                    prop_oneof![
                        2 => Just(me.clone()),
                        1 => (super::tests::kind(), near(base.clone()))
                            .prop_map(move |(kind, id)| (kind, system(kind, id))),
                    ]
                    .boxed()
                };
                (
                    person(),
                    prop::collection::vec(
                        (person(), stored().prop_filter("stored", |s| s != "ghost")),
                        0..4,
                    ),
                    prop::option::of((
                        prop_oneof![
                            3 => prop::sample::select(vec![
                                ("acme", "acme"),
                                ("acme", "sales"),
                                ("acme", "emea"),
                                ("sales", "emea"),
                                ("partners", "emea"),
                                ("sales", "sales_"),
                            ])
                            .prop_map(|(s, r)| (s.to_string(), r.to_string())),
                            1 => (stored(), stored()),
                        ],
                        prop_oneof![
                            3 => person().prop_map(|(kind, id)| Granted::Member(kind, id)),
                            1 => stored().prop_map(Granted::Scope),
                        ],
                    )),
                    prop::collection::vec(stored(), 0..3),
                    prop::collection::vec(parent(), 0..3),
                    stored(),
                    prop::sample::select(vec!["MEMBER", "WITHIN", "LINKED", "LINKED", "member"]),
                )
            })
            .prop_map(
                |((kind, principal), memberships, link, open, parents, granted, action)| Scoped {
                    kind,
                    principal,
                    memberships: memberships
                        .into_iter()
                        .map(|((kind, id), scope)| (kind, id, scope))
                        .collect(),
                    link: link.map(|((scope, resource), grantee)| Link {
                        scope,
                        resource,
                        grantee,
                    }),
                    open,
                    parents,
                    granted,
                    action: action.to_string(),
                },
            )
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(256))]

        #[test]
        fn scopes_memberships_and_links_reach_exactly_whom_they_name(case in scoped_case()) {
            scoped(&case);
        }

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
