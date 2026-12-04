//! Who may call what: the same credentials, `Authenticator` and Cedar gate as REST.
//!
//! Credentials are lifted by [`jenny_core::credentials::lift`], the code REST calls too,
//! from the call's metadata (HTTP/2 headers), its peer address ([`Peer`]) and its
//! connection's [`ClientCertificate`](jenny_core::domain::ClientCertificate), which
//! `jenny-server` puts into every request on a TLS listener. They are verified by the
//! [`Authenticator`] port, so introspection, userinfo, stored profiles and signed-key
//! revocation apply unchanged.
//!
//! The gate asks the [`Authorizer`] about the declared method, never the raw path
//! (ADR-011, ADR-021 Decisions 9). For `/notes.v1.Notes/Get` of a service mounted as
//! `notes` on the adapter `my-notes`:
//!
//! | | |
//! |---|---|
//! | action | `/notes.v1.Notes/Get` |
//! | resource | [`GRPC_SERVICE_KIND`] `notes.v1.Notes`, within [`RESOURCE_KIND`] `urn:my-notes:notes`, within [`ADAPTER_KIND`] `urn:my-notes` |
//! | context | `path`: `/notes.v1.Notes/Get` |
//!
//! A REST `Routes` group mounted as `notes` on a `RestAdapter` named `my-notes` has the
//! same `Resource` and `Adapter` parents, so `resource in Resource::"urn:my-notes:notes"`
//! covers both protocols, as do the ADR-025 scopes loaded for it. A policy naming a
//! REST action (`Action::"GET"`) does not cover gRPC methods, which are actions of their
//! own.

use std::net::SocketAddr;
use std::sync::Arc;

use jenny_core::domain::Urn;
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer, Resource};

/// The entity kind of a gRPC service in the [`AccessRequest`] the gate sends.
pub const GRPC_SERVICE_KIND: &str = "GrpcService";
/// The entity kind of the resource a service is mounted under, shared with REST.
pub const RESOURCE_KIND: &str = "Resource";
/// The entity kind of the adapter, shared with REST.
pub const ADAPTER_KIND: &str = "Adapter";

/// The TCP peer of the connection a call arrived on, for
/// `server.forwarded_client_cert.trusted_proxies`. `jenny-server` puts it into every
/// request's extensions; without it a forwarded certificate is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer(pub SocketAddr);

/// Verify the call's credentials and put the principal into its
/// [`Context`](jenny_core::port::Context), as `jenny_rest::security::Authentication`
/// does for requests.
///
/// A refused credential is `UNAUTHENTICATED`; an authenticator that answers
/// `AuthenticationError::Unavailable` gives `UNAVAILABLE` with its retry hint.
#[derive(Clone)]
pub struct Authentication {
    pub(crate) authenticator: Arc<dyn Authenticator>,
    pub(crate) required: bool,
}

impl Authentication {
    /// Refuse every call without valid credentials.
    pub fn required(authenticator: Arc<dyn Authenticator>) -> Self {
        Self {
            authenticator,
            required: true,
        }
    }

    /// Attach a principal when credentials are present, and carry on anonymously when
    /// there are none. Present and invalid credentials are still refused.
    pub fn optional(authenticator: Arc<dyn Authenticator>) -> Self {
        Self {
            authenticator,
            required: false,
        }
    }
}

/// Gate every call on an [`Authorizer`], and hand it on to use cases through the
/// context, as `jenny_rest::security::Authorization` does.
///
/// A call without a principal is `UNAUTHENTICATED`; a denial, a failed evaluation, or a
/// method the service does not declare is `PERMISSION_DENIED`; an authorizer that cannot
/// decide now (stored scopes stale or not loaded) is `UNAVAILABLE` with
/// [`RETRY_PUSHBACK`](crate::RETRY_PUSHBACK).
#[derive(Clone)]
pub struct Authorization {
    pub(crate) authorizer: Arc<dyn Authorizer>,
}

impl Authorization {
    pub fn new(authorizer: Arc<dyn Authorizer>) -> Self {
        Self { authorizer }
    }
}

/// What the gate asks about a call to `path` (`/notes.v1.Notes/Get`) of `service`
/// mounted as `resource` on an adapter.
pub fn access_request(resource: &Urn, service: &str, path: &str) -> AccessRequest {
    let target = Resource::new(GRPC_SERVICE_KIND, service).within(
        Resource::new(RESOURCE_KIND, resource).within(Resource::new(
            ADAPTER_KIND,
            format!("urn:{}", resource.name()),
        )),
    );
    AccessRequest::new(path, target).with_context("path", path)
}

/// The Cedar schema declarations the gate's requests need, for a service whose
/// policies have a schema: the [`GRPC_SERVICE_KIND`] entity type, in the `Resource` a
/// REST schema declares already, and one action per method of `services`, which
/// applies to `User` and `Certificate` principals (a caller that authenticated with a
/// client certificate) on a `GrpcService` with the context `{ path: String }`.
///
/// ```text
/// entity GrpcService in [Resource];
/// action "/notes.v1.Notes/Get", "/notes.v1.Notes/Update"
///   appliesTo { principal: [User, Certificate], resource: [GrpcService], context: { path: String } };
/// ```
///
/// `jenny-server` merges it into the schema of `security.policies`
/// (`CedarAuthorizer::add_schema_fragment`), as the identity schema's `User` type is
/// merged; the service's own schema declares `User`, `Certificate`, `Resource` and `Adapter` (see
/// `docs/data/cedar/http.cedarschema`), and must not declare these itself. `None` when
/// there are no methods.
pub fn cedar_schema<'a>(
    services: impl IntoIterator<Item = &'a jenny_core::proto::ServiceDescriptor>,
) -> Option<String> {
    let mut actions: Vec<String> = services
        .into_iter()
        .flat_map(|service| {
            service
                .methods
                .iter()
                .map(|method| format!("{:?}", method.path(service)))
        })
        .collect();
    if actions.is_empty() {
        return None;
    }
    actions.sort();
    Some(format!(
        "entity {GRPC_SERVICE_KIND} in [{RESOURCE_KIND}];\naction {}\n  appliesTo {{ \
         principal: [User, Certificate], resource: [{GRPC_SERVICE_KIND}], context: {{ path: String }} }};\n",
        actions.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_declares_the_service_type_and_an_action_per_method() {
        use jenny_core::proto::{MessageDescriptor, MethodDescriptor, ServiceDescriptor};
        static EMPTY: MessageDescriptor = MessageDescriptor {
            name: "Empty",
            doc: &[],
            fields: &[],
            oneof: None,
            reserved_numbers: &[],
            reserved_names: &[],
        };
        let method = |name: &str| MethodDescriptor {
            name: name.to_string(),
            input: &EMPTY,
            output: &EMPTY,
            client_streaming: false,
            server_streaming: false,
        };
        let mut service = ServiceDescriptor::new("notes.v1.Notes");
        service.methods = vec![method("Update"), method("Get")];
        assert_eq!(
            cedar_schema([&service]).unwrap(),
            "entity GrpcService in [Resource];\naction \"/notes.v1.Notes/Get\", \
             \"/notes.v1.Notes/Update\"\n  appliesTo { principal: [User, Certificate], resource: \
             [GrpcService], context: { path: String } };\n"
        );
        assert!(cedar_schema([&ServiceDescriptor::new("a.B")]).is_none());
    }

    #[test]
    fn the_method_path_is_the_action_on_the_service_in_its_resource() {
        let resource = Urn::root("my-notes").unwrap().child("notes").unwrap();
        let request = access_request(&resource, "notes.v1.Notes", "/notes.v1.Notes/Get");
        assert_eq!(request.action(), "/notes.v1.Notes/Get");
        let target = request.resource();
        assert_eq!(target.kind(), GRPC_SERVICE_KIND);
        assert_eq!(target.id(), "notes.v1.Notes");
        let parent = &target.parents()[0];
        assert_eq!(
            (parent.kind(), parent.id()),
            (RESOURCE_KIND, "urn:my-notes:notes")
        );
        let adapter = &parent.parents()[0];
        assert_eq!(
            (adapter.kind(), adapter.id()),
            (ADAPTER_KIND, "urn:my-notes")
        );
    }
}
