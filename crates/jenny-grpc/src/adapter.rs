//! The gRPC driving adapter: services mounted under resource names.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use jenny_core::domain::Urn;
use jenny_core::proto::{ProtoContract, ServiceDescriptor};
use jenny_core::streams::StreamLimits;

use crate::routes::{GrpcRoutes, Method};
use crate::security::{Authentication, Authorization};

/// Exposes use cases over gRPC: the counterpart of `jenny_rest::RestAdapter`.
///
/// Its `name` roots the URN of every service mounted on it, and each service is mounted
/// under a **resource name**: a service mounted as `notes` on `my-notes` is
/// `Resource::"urn:my-notes:notes"` to the authorizer, the same entity a REST `Routes`
/// group named `notes` on a `RestAdapter` named `my-notes` is. One Cedar policy, and the
/// ADR-025 scopes loaded for that resource, then cover both protocols.
///
/// Every service sits in the package of a [`ProtoContract`] given with
/// [`contract`](Self::contract) before it is mounted, and its request and response
/// messages must be registered there; [`mount`](Self::mount) adds the service to the
/// contract, so the rendered `.proto` and reflection describe it, and fails otherwise.
///
/// ```
/// # use jenny_core::proto::ProtoContract;
/// use jenny_grpc::{GrpcAdapter, GrpcRoutes};
///
/// let adapter = GrpcAdapter::new("my-notes")?
///     .contract(ProtoContract::new("notes.v1"))
///     .mount("notes", GrpcRoutes::service("notes.v1.Notes"))?;
/// assert_eq!(adapter.contracts()[0].services().count(), 1);
/// # Ok::<(), anyhow::Error>(())
/// ```
///
/// Authentication and authorization are given to the adapter, not layered:
/// [`authenticate`](Self::authenticate) and [`authorize`](Self::authorize). The message
/// size limit defaults to the server's (`server.grpc.max_message_size`, itself
/// `server.body_limit` unless set).
pub struct GrpcAdapter {
    urn: Urn,
    contracts: BTreeMap<String, ProtoContract>,
    services: Vec<MountedService>,
    authentication: Option<Authentication>,
    authorization: Option<Authorization>,
    max_message_size: Option<usize>,
    stream_limits: Option<StreamLimits>,
}

/// One mounted service: what the router dispatches to.
pub(crate) struct MountedService {
    pub(crate) resource: Urn,
    pub(crate) descriptor: ServiceDescriptor,
    pub(crate) methods: HashMap<String, Arc<dyn Method<()>>>,
}

impl GrpcAdapter {
    /// Fails when `name` is not a valid URN segment.
    pub fn new(name: impl Into<String>) -> anyhow::Result<Self> {
        Ok(Self {
            urn: Urn::root(name)?,
            contracts: BTreeMap::new(),
            services: Vec::new(),
            authentication: None,
            authorization: None,
            max_message_size: None,
            stream_limits: None,
        })
    }

    /// The contract of one package; services of that package mounted later are added to
    /// it. Give one per package the adapter serves.
    pub fn contract(mut self, contract: ProtoContract) -> Self {
        self.contracts
            .insert(contract.package().to_string(), contract);
        self
    }

    /// Mount `service` under the resource name `resource`.
    ///
    /// Fails when `resource` is not a valid URN segment or is already taken on this
    /// adapter, when the service's package has no [`contract`](Self::contract), or when
    /// the contract refuses it: a request or response type it does not contain, a
    /// service registered twice, or a method declared twice.
    pub fn mount(mut self, resource: &str, service: GrpcRoutes) -> anyhow::Result<Self> {
        let urn = self.urn.clone().child(resource)?;
        if self.services.iter().any(|mounted| mounted.resource == urn) {
            anyhow::bail!(
                "two gRPC services are mounted as `{resource}` on the adapter `{}`; a resource \
                 name holds one service",
                self.urn.name()
            );
        }
        let (descriptor, methods, refused) = service.into_parts();
        if let Some(refused) = refused {
            anyhow::bail!("the gRPC service `{}`: {refused}", descriptor.name);
        }
        let package = descriptor.package().to_string();
        let Some(contract) = self.contracts.remove(&package) else {
            anyhow::bail!(
                "the gRPC service `{}` is in the package `{package}`, but the adapter `{}` has \
                 no contract for it: call `.contract(ProtoContract::new(\"{package}\")…)` \
                 before `.mount(…)`",
                descriptor.name,
                self.urn.name()
            );
        };
        let contract = match contract.clone().try_service(descriptor.clone()) {
            Ok(contract) => contract,
            Err(error) => {
                self.contracts.insert(package, contract);
                anyhow::bail!("{error}");
            }
        };
        self.contracts.insert(package, contract);
        self.services.push(MountedService {
            resource: urn,
            descriptor,
            methods: methods.into_iter().collect(),
        });
        Ok(self)
    }

    /// Verify credentials on every call.
    pub fn authenticate(mut self, authentication: Authentication) -> Self {
        self.authentication = Some(authentication);
        self
    }

    /// Gate every call on Cedar (or another [`Authorizer`](jenny_core::port::outbound::Authorizer)),
    /// after authentication.
    pub fn authorize(mut self, authorization: Authorization) -> Self {
        self.authorization = Some(authorization);
        self
    }

    /// The largest request message accepted, in bytes; a larger one is
    /// `RESOURCE_EXHAUSTED`. Code beats configuration, as `RestAdapter::at` does.
    pub fn max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = Some(bytes);
        self
    }

    pub(crate) fn configured_max_message_size(&self) -> Option<usize> {
        self.max_message_size
    }

    /// The open-stream limits every server-streaming method of this adapter counts
    /// against: `jenny-server` hands over the same [`StreamLimits`] its REST streams use
    /// (`server.streams`) unless code set them here first. Without any, plain server
    /// streams are unlimited, and event streams and live resources use
    /// [`StreamRuntime::shared_default`](jenny_core::streams::StreamRuntime::shared_default)'s.
    pub fn stream_limits(mut self, limits: StreamLimits) -> Self {
        self.stream_limits = Some(limits);
        self
    }

    /// The limits set with [`stream_limits`](Self::stream_limits), if any.
    pub fn configured_stream_limits(&self) -> Option<&StreamLimits> {
        self.stream_limits.as_ref()
    }

    pub fn urn(&self) -> &Urn {
        &self.urn
    }

    pub fn name(&self) -> &str {
        self.urn.name()
    }

    /// The contracts, with every mounted service added: what `cargo jenny proto` and
    /// the contract test render, and what reflection answers from.
    pub fn contracts(&self) -> Vec<&ProtoContract> {
        self.contracts.values().collect()
    }

    /// Each mounted service's resource URN and full name.
    pub fn services(&self) -> impl Iterator<Item = (&Urn, &ServiceDescriptor)> {
        self.services
            .iter()
            .map(|mounted| (&mounted.resource, &mounted.descriptor))
    }

    /// The Cedar declarations of this adapter's methods: see
    /// [`security::cedar_schema`](crate::security::cedar_schema).
    pub fn cedar_schema(&self) -> Option<String> {
        crate::security::cedar_schema(self.services.iter().map(|mounted| &mounted.descriptor))
    }

    /// Whether calls are gated on an authorizer.
    pub fn is_authorized(&self) -> bool {
        self.authorization.is_some()
    }

    pub(crate) fn into_parts(self) -> Parts {
        Parts {
            services: self.services,
            authentication: self.authentication,
            authorization: self.authorization,
            stream_limits: self.stream_limits,
        }
    }
}

/// What the router takes from an adapter.
pub(crate) struct Parts {
    pub(crate) services: Vec<MountedService>,
    pub(crate) authentication: Option<Authentication>,
    pub(crate) authorization: Option<Authorization>,
    pub(crate) stream_limits: Option<StreamLimits>,
}
