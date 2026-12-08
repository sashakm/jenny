//! jenny-grpc end to end, in-process: a `tonic::client::Grpc` with `ProstCodec`, no
//! generated client, against a `GrpcRouter`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt as _;
use http::uri::PathAndQuery;
use jenny_core::credentials::{ForwardedCertificateFormat, ForwardedClientCertificates};
use jenny_core::domain::{
    AuthenticationError, AuthorizationError, ClientCertificate, Credentials, DomainError, Principal,
};
use jenny_core::port::Context;
use jenny_core::port::outbound::{AccessRequest, Authenticator, Authorizer};
use jenny_core::proto::ProtoContract;
use jenny_grpc::security::{Authentication, Authorization, Peer};
use jenny_grpc::{
    GrpcAdapter, GrpcError, GrpcHealth, GrpcReflection, GrpcResult, GrpcRouter, GrpcRoutes, State,
};
use jenny_macros::Dto;
use tokio::sync::watch;
use tonic::{Code, Request, Status};
use tonic_prost::ProstCodec;

/// The id of a note.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct NoteId {
    #[dto(tag = 1, not_empty, max_len = 64)]
    id: String,
}

/// A note.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct Note {
    #[dto(tag = 1)]
    id: String,
    #[dto(tag = 2)]
    title: String,
}

/// A listing, in REST's syntax.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct ListNotes {
    #[dto(tag = 1)]
    page: u32,
    #[dto(tag = 2)]
    page_size: u32,
    #[dto(tag = 3)]
    sort: Vec<String>,
    #[dto(tag = 4)]
    filter: Vec<String>,
}

/// A page of notes.
#[derive(Clone, Debug, Default, PartialEq, Dto)]
#[dto(krate = ::jenny_core)]
pub struct NoteList {
    #[dto(tag = 1)]
    items: Vec<Note>,
}

/// A message the methods do not take: field 1 is a number, not a string.
#[derive(Clone, PartialEq, prost::Message)]
struct NotANoteId {
    #[prost(uint64, tag = "1")]
    id: u64,
}

#[derive(Clone)]
struct Notes {
    /// What the last call's context said: principal and whether it may authorize.
    seen: Arc<Mutex<Vec<String>>>,
}

async fn get(State(notes): State<Notes>, cx: Context, request: NoteId) -> GrpcResult<Note> {
    notes.seen.lock().unwrap().push(format!(
        "{} {}",
        cx.principal()
            .map(|p| p.id().to_string())
            .unwrap_or_default(),
        cx.authorizer().is_some()
    ));
    let error = match request.id.as_str() {
        "missing" => DomainError::not_found(),
        "invalid" => DomainError::invalid("no"),
        "anonymous" => DomainError::unauthenticated("who?"),
        "forbidden" => DomainError::forbidden("no"),
        "conflict" => DomainError::conflict("taken"),
        "stale" => DomainError::stale("version 3 is not 2"),
        "yourself" => DomainError::unprocessable("nobody can follow themselves"),
        "broken" => DomainError::internal("password=hunter2 at db-7"),
        id => {
            return Ok(Note {
                id: id.to_string(),
                title: format!("note {id}"),
            });
        }
    };
    Err(error.into())
}

async fn update(State(_): State<Notes>, _: Context, request: Note) -> GrpcResult<Note> {
    Ok(request)
}

async fn watch_note(
    State(_): State<Notes>,
    _: Context,
    request: NoteId,
) -> GrpcResult<futures::stream::BoxStream<'static, GrpcResult<Note>>> {
    if request.id == "forever" {
        return Ok(futures::stream::pending().boxed());
    }
    Ok(futures::stream::iter((1..=3).map(move |n| {
        Ok(Note {
            id: request.id.clone(),
            title: format!("version {n}"),
        })
    }))
    .boxed())
}

async fn list(State(_): State<Notes>, _: Context, request: ListNotes) -> GrpcResult<NoteList> {
    let criteria = jenny_grpc::listing(
        request.page,
        request.page_size,
        &request.sort,
        &request.filter,
    )?;
    Ok(NoteList {
        items: criteria
            .filter
            .iter()
            .map(|filter| Note {
                id: filter.path().to_string(),
                title: filter.value().to_string(),
            })
            .collect(),
    })
}

fn contract() -> ProtoContract {
    ProtoContract::new("notes.v1")
        .message::<NoteId>()
        .message::<Note>()
        .message::<ListNotes>()
        .message::<NoteList>()
}

fn service(notes: Notes) -> GrpcRoutes {
    GrpcRoutes::service("notes.v1.Notes")
        .describe("Notes over gRPC.")
        .unary("Get", get)
        .unary("Update", update)
        .unary("List", list)
        .server_streaming("Watch", watch_note)
        .with_state(notes)
}

fn notes() -> Notes {
    Notes {
        seen: Arc::new(Mutex::new(Vec::new())),
    }
}

fn adapter(notes: Notes) -> GrpcAdapter {
    GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount("notes", service(notes))
        .unwrap()
}

struct Server {
    router: GrpcRouter,
    stop: watch::Sender<bool>,
}

fn server(adapter: GrpcAdapter) -> Server {
    let (stop, stopping) = watch::channel(false);
    let router = GrpcRouter::new(stopping).adapter(adapter, 1024).unwrap();
    Server { router, stop }
}

type Client = tonic::client::Grpc<GrpcRouter>;

fn client(server: &Server) -> Client {
    tonic::client::Grpc::new(server.router.clone())
}

async fn unary<Req, Resp>(
    client: &mut Client,
    path: &'static str,
    request: Request<Req>,
) -> Result<tonic::Response<Resp>, Status>
where
    Req: prost::Message + Send + Sync + 'static,
    Resp: prost::Message + Default + Send + Sync + 'static,
{
    client.ready().await.unwrap();
    client
        .unary(
            request,
            PathAndQuery::from_static(path),
            ProstCodec::<Req, Resp>::default(),
        )
        .await
}

async fn get_note(client: &mut Client, request: Request<NoteId>) -> Result<Note, Status> {
    unary(client, "/notes.v1.Notes/Get", request)
        .await
        .map(tonic::Response::into_inner)
}

fn id(id: &str) -> Request<NoteId> {
    Request::new(NoteId { id: id.to_string() })
}

#[tokio::test]
async fn a_unary_call_answers_and_echoes_a_minted_request_id() {
    let server = server(adapter(notes()));
    let response = unary::<NoteId, Note>(&mut client(&server), "/notes.v1.Notes/Get", id("7"))
        .await
        .unwrap();
    let request_id = response.metadata().get("x-request-id").unwrap();
    assert!(uuid::Uuid::parse_str(request_id.to_str().unwrap()).is_ok());
    assert_eq!(response.into_inner().title, "note 7");
}

#[tokio::test]
async fn an_inbound_request_id_is_kept() {
    let server = server(adapter(notes()));
    let request_id = uuid::Uuid::new_v4().to_string();
    let mut request = id("7");
    request
        .metadata_mut()
        .insert("x-request-id", request_id.parse().unwrap());
    let response = unary::<NoteId, Note>(&mut client(&server), "/notes.v1.Notes/Get", request)
        .await
        .unwrap();
    assert_eq!(
        response.metadata().get("x-request-id").unwrap(),
        &request_id
    );
}

#[tokio::test]
async fn a_server_stream_sends_every_message() {
    let server = server(adapter(notes()));
    let mut client = client(&server);
    client.ready().await.unwrap();
    let mut stream = client
        .server_streaming(
            id("7"),
            PathAndQuery::from_static("/notes.v1.Notes/Watch"),
            ProstCodec::<NoteId, Note>::default(),
        )
        .await
        .unwrap()
        .into_inner();
    let mut titles = Vec::new();
    while let Some(note) = stream.message().await.unwrap() {
        titles.push(note.title);
    }
    assert_eq!(titles, ["version 1", "version 2", "version 3"]);
}

#[tokio::test]
async fn a_server_stream_ends_unavailable_on_shutdown() {
    let server = server(adapter(notes()));
    let mut client = client(&server);
    client.ready().await.unwrap();
    let mut stream = client
        .server_streaming(
            id("forever"),
            PathAndQuery::from_static("/notes.v1.Notes/Watch"),
            ProstCodec::<NoteId, Note>::default(),
        )
        .await
        .unwrap()
        .into_inner();
    server.stop.send(true).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("the stream ends on shutdown")
        .unwrap_err();
    assert_eq!(ended.code(), Code::Unavailable);
}

#[tokio::test]
async fn each_domain_error_is_its_status_and_internal_details_stay_in() {
    let server = server(adapter(notes()));
    let mut client = client(&server);
    for (name, code) in [
        ("missing", Code::NotFound),
        ("invalid", Code::InvalidArgument),
        ("anonymous", Code::Unauthenticated),
        ("forbidden", Code::PermissionDenied),
        ("conflict", Code::Aborted),
        ("stale", Code::FailedPrecondition),
        ("yourself", Code::InvalidArgument),
        ("broken", Code::Internal),
    ] {
        let status = get_note(&mut client, id(name)).await.unwrap_err();
        assert_eq!(status.code(), code, "{name}");
        assert!(!status.message().contains("hunter2"), "{name}");
    }
}

#[tokio::test]
async fn an_invalid_request_is_refused_before_the_handler_with_its_issues() {
    let notes = notes();
    let server = server(adapter(notes.clone()));
    let status = get_note(&mut client(&server), id("")).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("id"), "{}", status.message());
    assert!(
        notes.seen.lock().unwrap().is_empty(),
        "the handler never ran"
    );
}

#[tokio::test]
async fn an_undecodable_request_is_invalid_argument() {
    let server = server(adapter(notes()));
    let status = unary::<NotANoteId, Note>(
        &mut client(&server),
        "/notes.v1.Notes/Get",
        Request::new(NotANoteId { id: 7 }),
    )
    .await
    .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
}

#[tokio::test]
async fn a_message_over_the_limit_is_resource_exhausted() {
    let server = server(adapter(notes()).max_message_size(16));
    let status = get_note(&mut client(&server), id(&"x".repeat(40)))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::ResourceExhausted, "{status:?}");
}

#[tokio::test]
async fn an_unknown_service_or_method_is_unimplemented_without_a_gate() {
    let server = server(adapter(notes()));
    let mut client = client(&server);
    for path in ["/notes.v1.Notes/Nope", "/other.v1.Other/Get"] {
        let status = unary::<NoteId, Note>(
            &mut client,
            Box::leak(path.to_string().into_boxed_str()),
            id("1"),
        )
        .await
        .unwrap_err();
        assert_eq!(status.code(), Code::Unimplemented, "{path}");
    }
}

#[tokio::test]
async fn listings_take_the_rest_syntax_in_string_fields() {
    let server = server(adapter(notes()));
    let mut client = client(&server);
    let list = unary::<ListNotes, NoteList>(
        &mut client,
        "/notes.v1.Notes/List",
        Request::new(ListNotes {
            page: 2,
            page_size: 10,
            sort: vec!["-title".into()],
            filter: vec!["status:eq:active".into(), "title:contains:milk".into()],
        }),
    )
    .await
    .unwrap()
    .into_inner();
    let filters: Vec<_> = list
        .items
        .iter()
        .map(|n| (n.id.as_str(), n.title.as_str()))
        .collect();
    assert_eq!(filters, [("status", "active"), ("title", "milk")]);

    let status = unary::<ListNotes, NoteList>(
        &mut client,
        "/notes.v1.Notes/List",
        Request::new(ListNotes {
            filter: vec!["justapath".into()],
            ..Default::default()
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert!(status.message().contains("missing a value"));
}

// --- authentication and authorization ---------------------------------------------

struct Keys;

#[async_trait]
impl Authenticator for Keys {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<Principal, AuthenticationError> {
        match credentials {
            Credentials::JsonWebToken(token) if token == "good" => {
                Ok(Principal::builder("alice").build())
            }
            Credentials::JsonWebToken(token) if token == "down" => Err(
                AuthenticationError::unavailable("the issuer is down", Duration::from_secs(2)),
            ),
            Credentials::Certificate(certificate) if certificate.leaf() == b"client" => {
                Ok(Principal::builder("service-b").build())
            }
            _ => Err(AuthenticationError::unauthenticated("refused")),
        }
    }
}

/// Permits `/notes.v1.Notes/Get` only, and records what it was asked.
#[derive(Default)]
struct OnlyGet(Mutex<Vec<AccessRequest>>);

#[async_trait]
impl Authorizer for OnlyGet {
    async fn authorize(
        &self,
        _: &Principal,
        request: &AccessRequest,
    ) -> Result<(), AuthorizationError> {
        self.0.lock().unwrap().push(request.clone());
        if request.action() == "/notes.v1.Notes/Get" {
            Ok(())
        } else {
            Err(AuthorizationError::denied("not that one"))
        }
    }
}

fn bearer(mut request: Request<NoteId>, token: &str) -> Request<NoteId> {
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

#[tokio::test]
async fn required_authentication_refuses_missing_bad_and_unavailable_credentials() {
    let notes = notes();
    let server =
        server(adapter(notes.clone()).authenticate(Authentication::required(Arc::new(Keys))));
    let mut client = client(&server);

    assert_eq!(
        get_note(&mut client, id("1")).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    assert_eq!(
        get_note(&mut client, bearer(id("1"), "bad"))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let mut malformed = id("1");
    malformed
        .metadata_mut()
        .insert("authorization", "Digest x".parse().unwrap());
    assert_eq!(
        get_note(&mut client, malformed).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let down = get_note(&mut client, bearer(id("1"), "down"))
        .await
        .unwrap_err();
    assert_eq!(down.code(), Code::Unavailable);
    assert_eq!(
        down.metadata().get("grpc-retry-pushback-ms").unwrap(),
        "2000"
    );

    get_note(&mut client, bearer(id("1"), "good"))
        .await
        .unwrap();
    assert_eq!(notes.seen.lock().unwrap().as_slice(), ["alice false"]);
}

#[tokio::test]
async fn optional_authentication_lets_anonymous_calls_through_but_not_bad_ones() {
    let server = server(adapter(notes()).authenticate(Authentication::optional(Arc::new(Keys))));
    let mut client = client(&server);
    get_note(&mut client, id("1")).await.unwrap();
    assert_eq!(
        get_note(&mut client, bearer(id("1"), "bad"))
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
}

#[tokio::test]
async fn the_gate_asks_about_the_method_on_the_service_in_its_resource() {
    let notes = notes();
    let authorizer = Arc::new(OnlyGet::default());
    let server = server(
        adapter(notes.clone())
            .authenticate(Authentication::optional(Arc::new(Keys)))
            .authorize(Authorization::new(authorizer.clone())),
    );
    let mut client = client(&server);

    get_note(&mut client, bearer(id("1"), "good"))
        .await
        .unwrap();
    // The authorizer reached the handler's context.
    assert_eq!(notes.seen.lock().unwrap().as_slice(), ["alice true"]);
    let asked = authorizer.0.lock().unwrap()[0].clone();
    assert_eq!(asked.action(), "/notes.v1.Notes/Get");
    assert_eq!(asked.resource().kind(), "GrpcService");
    assert_eq!(asked.resource().id(), "notes.v1.Notes");
    let resource = &asked.resource().parents()[0];
    assert_eq!(
        (resource.kind(), resource.id()),
        ("Resource", "urn:my-notes:notes")
    );
    let adapter = &resource.parents()[0];
    assert_eq!((adapter.kind(), adapter.id()), ("Adapter", "urn:my-notes"));

    // Another method is denied; no principal is a missing credential; a method the
    // service does not declare is denied before any lookup.
    let mut update = Request::new(Note::default());
    update
        .metadata_mut()
        .insert("authorization", "Bearer good".parse().unwrap());
    let denied = unary::<Note, Note>(&mut client, "/notes.v1.Notes/Update", update)
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    assert_eq!(
        get_note(&mut client, id("1")).await.unwrap_err().code(),
        Code::Unauthenticated
    );
    let unknown = unary::<NoteId, Note>(
        &mut client,
        "/notes.v1.Notes/Delete",
        bearer(id("1"), "good"),
    )
    .await
    .unwrap_err();
    assert_eq!(unknown.code(), Code::PermissionDenied);
}

/// Cannot decide anything, as an authorizer whose stored scopes are stale.
struct CannotDecide;

#[async_trait]
impl Authorizer for CannotDecide {
    async fn authorize(&self, _: &Principal, _: &AccessRequest) -> Result<(), AuthorizationError> {
        Err(AuthorizationError::unavailable(
            "the scopes have not loaded yet",
            std::time::Duration::from_secs(10),
        ))
    }
}

#[tokio::test]
async fn a_gate_that_cannot_decide_is_unavailable_with_the_pushback() {
    let notes = notes();
    let server = server(
        adapter(notes.clone())
            .authenticate(Authentication::optional(Arc::new(Keys)))
            .authorize(Authorization::new(Arc::new(CannotDecide))),
    );
    let mut client = client(&server);

    let status = get_note(&mut client, bearer(id("1"), "good"))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    assert_eq!(
        status.metadata().get(jenny_grpc::RETRY_PUSHBACK).unwrap(),
        "10000"
    );
    assert!(notes.seen.lock().unwrap().is_empty());
}

/// The router behind what `jenny-server` puts into every request.
#[derive(Clone)]
struct Connected {
    router: GrpcRouter,
    peer: SocketAddr,
    certificate: Option<ClientCertificate>,
    forwarded: Option<ForwardedClientCertificates>,
}

impl tower::Service<http::Request<tonic::body::Body>> for Connected {
    type Response = http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = futures::future::BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        tower::Service::<http::Request<tonic::body::Body>>::poll_ready(&mut self.router, cx)
    }

    fn call(&mut self, mut request: http::Request<tonic::body::Body>) -> Self::Future {
        request.extensions_mut().insert(Peer(self.peer));
        if let Some(certificate) = &self.certificate {
            request.extensions_mut().insert(certificate.clone());
        }
        if let Some(forwarded) = &self.forwarded {
            request.extensions_mut().insert(forwarded.clone());
        }
        Box::pin(self.router.call(request))
    }
}

#[tokio::test]
async fn a_client_certificate_authenticates_and_an_untrusted_forwarded_one_is_refused() {
    let notes = notes();
    let server =
        server(adapter(notes.clone()).authenticate(Authentication::required(Arc::new(Keys))));
    let mut connected = Connected {
        router: server.router.clone(),
        peer: "192.0.2.1:4000".parse().unwrap(),
        certificate: Some(ClientCertificate::new(b"client".to_vec(), [])),
        forwarded: Some(
            ForwardedClientCertificates::new(
                ForwardedCertificateFormat::Xfcc,
                ["10.0.0.0/8".parse().unwrap()],
            )
            .unwrap(),
        ),
    };
    let mut client = tonic::client::Grpc::new(connected.clone());
    client.ready().await.unwrap();
    client
        .unary::<NoteId, Note, _>(
            id("1"),
            PathAndQuery::from_static("/notes.v1.Notes/Get"),
            ProstCodec::default(),
        )
        .await
        .unwrap();
    assert_eq!(notes.seen.lock().unwrap().as_slice(), ["service-b false"]);

    connected.certificate = None;
    let mut client = tonic::client::Grpc::new(connected);
    client.ready().await.unwrap();
    let mut forwarded = id("1");
    forwarded
        .metadata_mut()
        .insert("x-forwarded-client-cert", "Cert=abc".parse().unwrap());
    let refused = client
        .unary::<NoteId, Note, _>(
            forwarded,
            PathAndQuery::from_static("/notes.v1.Notes/Get"),
            ProstCodec::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::Unauthenticated);
    assert!(
        refused.message().contains("trusted proxy"),
        "{}",
        refused.message()
    );
}

// --- metrics ---------------------------------------------------------------------------

#[tokio::test]
async fn calls_are_measured_with_bounded_labels() {
    let recording = jenny_core::testing::metrics::recording();
    let adapter = GrpcAdapter::new("metered")
        .unwrap()
        .contract(
            ProtoContract::new("metered.v1")
                .message::<NoteId>()
                .message::<Note>(),
        )
        .mount(
            "notes",
            GrpcRoutes::service("metered.v1.Notes")
                .unary("Get", get)
                .with_state(notes()),
        )
        .unwrap();
    let server = server(adapter);
    let mut client = client(&server);
    unary::<NoteId, Note>(&mut client, "/metered.v1.Notes/Get", id("1"))
        .await
        .unwrap();
    unary::<NoteId, Note>(&mut client, "/metered.v1.Notes/Get", id("missing"))
        .await
        .unwrap_err();
    unary::<NoteId, Note>(&mut client, "/metered.v1.Notes/x123", id("1"))
        .await
        .unwrap_err();

    let points: Vec<_> = recording
        .points("rpc.server.call.duration")
        .into_iter()
        .filter(|p| p.attribute("rpc.service") == Some("metered.v1.Notes"))
        .collect();
    let seen: Vec<_> = points
        .iter()
        .map(|p| {
            let mut keys: Vec<_> = p.attributes.keys().copied().collect();
            keys.sort();
            assert_eq!(
                keys,
                [
                    "rpc.grpc.status_code",
                    "rpc.method",
                    "rpc.service",
                    "rpc.system"
                ]
            );
            (
                p.attribute("rpc.method").unwrap().to_string(),
                p.attribute("rpc.grpc.status_code").unwrap().to_string(),
            )
        })
        .collect();
    assert!(seen.contains(&("Get".into(), "0".into())), "{seen:?}");
    assert!(seen.contains(&("Get".into(), "5".into())), "{seen:?}");
    assert!(seen.contains(&("other".into(), "12".into())), "{seen:?}");
}

// --- health and reflection -------------------------------------------------------------

#[tokio::test]
async fn health_follows_readiness_and_knows_only_the_services_served() {
    use jenny_grpc::health::{HealthCheckRequest, HealthCheckResponse, ServingStatus};
    let ready = Arc::new(AtomicBool::new(true));
    let flag = ready.clone();
    let health = GrpcHealth::new(["notes.v1.Notes".to_string()], move || {
        let ready = flag.load(Ordering::SeqCst);
        Box::pin(async move { ready })
    });
    let (stop, stopping) = watch::channel(false);
    let router = GrpcRouter::new(stopping)
        .adapter(adapter(notes()), 1024)
        .unwrap()
        .health(health, false)
        .unwrap();
    let mut client = tonic::client::Grpc::new(router);
    let mut check = async |service: &str| {
        client.ready().await.unwrap();
        client
            .unary::<HealthCheckRequest, HealthCheckResponse, _>(
                Request::new(HealthCheckRequest {
                    service: service.to_string(),
                }),
                PathAndQuery::from_static("/grpc.health.v1.Health/Check"),
                ProstCodec::default(),
            )
            .await
            .map(|response| response.into_inner().status)
    };
    assert_eq!(check("").await.unwrap(), ServingStatus::Serving as i32);
    assert_eq!(
        check("notes.v1.Notes").await.unwrap(),
        ServingStatus::Serving as i32
    );
    assert_eq!(
        check("nope.v1.Nope").await.unwrap_err().code(),
        Code::NotFound
    );
    ready.store(false, Ordering::SeqCst);
    assert_eq!(check("").await.unwrap(), ServingStatus::NotServing as i32);
    drop(stop);
}

#[tokio::test]
async fn health_watch_sends_the_status_and_then_its_changes() {
    use jenny_grpc::health::{HealthCheckRequest, HealthCheckResponse, ServingStatus};
    let ready = Arc::new(AtomicBool::new(true));
    let flag = ready.clone();
    let health = GrpcHealth::new([], move || {
        let ready = flag.load(Ordering::SeqCst);
        Box::pin(async move { ready })
    });
    let (_stop, stopping) = watch::channel(false);
    let router = GrpcRouter::new(stopping).health(health, false).unwrap();
    let mut client = tonic::client::Grpc::new(router);
    client.ready().await.unwrap();
    let mut stream = client
        .server_streaming::<HealthCheckRequest, HealthCheckResponse, _>(
            Request::new(HealthCheckRequest::default()),
            PathAndQuery::from_static("/grpc.health.v1.Health/Watch"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    let first = stream.message().await.unwrap().unwrap();
    assert_eq!(first.status, ServingStatus::Serving as i32);
    ready.store(false, Ordering::SeqCst);
    let next = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(next.status, ServingStatus::NotServing as i32);
}

#[tokio::test]
async fn reflection_lists_the_services_and_describes_them_when_enabled() {
    use jenny_grpc::reflection::{
        MessageRequest, MessageResponse, ServerReflectionRequest, ServerReflectionResponse,
    };
    use prost::Message as _;

    let adapter = adapter(notes());
    let reflection = GrpcReflection::new(
        adapter.contracts(),
        [jenny_grpc::health::HEALTH_SERVICE.to_string()],
    );
    let (_stop, stopping) = watch::channel(false);
    let router = GrpcRouter::new(stopping)
        .adapter(adapter, 1024)
        .unwrap()
        .reflection(reflection, false)
        .unwrap();
    let mut client = tonic::client::Grpc::new(router);
    client.ready().await.unwrap();
    let requests = futures::stream::iter([
        ServerReflectionRequest {
            host: String::new(),
            message_request: Some(MessageRequest::ListServices(String::new())),
        },
        ServerReflectionRequest {
            host: String::new(),
            message_request: Some(MessageRequest::FileContainingSymbol(
                "notes.v1.Notes.Get".into(),
            )),
        },
        ServerReflectionRequest {
            host: String::new(),
            message_request: Some(MessageRequest::FileByFilename("nope.proto".into())),
        },
    ]);
    let mut answers = client
        .streaming::<_, ServerReflectionRequest, ServerReflectionResponse, _>(
            Request::new(requests),
            PathAndQuery::from_static("/grpc.reflection.v1.ServerReflection/ServerReflectionInfo"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();

    let Some(MessageResponse::ListServicesResponse(list)) =
        answers.message().await.unwrap().unwrap().message_response
    else {
        panic!("not a list");
    };
    let names: Vec<_> = list.service.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "grpc.health.v1.Health",
            "grpc.reflection.v1.ServerReflection",
            "grpc.reflection.v1alpha.ServerReflection",
            "notes.v1.Notes"
        ]
    );

    let Some(MessageResponse::FileDescriptorResponse(files)) =
        answers.message().await.unwrap().unwrap().message_response
    else {
        panic!("not a file");
    };
    let file = prost_types::FileDescriptorProto::decode(files.file_descriptor_proto[0].as_slice())
        .unwrap();
    assert_eq!(file.name(), "notes.v1.proto");
    let service = &file.service[0];
    assert_eq!(service.name(), "Notes");
    let watch = service.method.iter().find(|m| m.name() == "Watch").unwrap();
    assert_eq!(watch.input_type(), ".notes.v1.NoteId");
    assert!(watch.server_streaming());

    let Some(MessageResponse::ErrorResponse(error)) =
        answers.message().await.unwrap().unwrap().message_response
    else {
        panic!("not an error");
    };
    assert_eq!(error.error_code, Code::NotFound as i32);
}

#[tokio::test]
async fn without_reflection_its_service_is_unimplemented() {
    let server = server(adapter(notes()));
    let status = unary::<NoteId, Note>(
        &mut client(&server),
        "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
        id("1"),
    )
    .await
    .unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented);
}

// --- the contract ----------------------------------------------------------------------

#[test]
fn mounting_registers_the_service_into_the_contract() {
    let adapter = adapter(notes());
    let rendered = adapter.contracts()[0].render();
    assert!(
        rendered.contains(
            "// Notes over gRPC.\nservice Notes {\n  rpc Get(NoteId) returns (Note);\n  \
             rpc List(ListNotes) returns (NoteList);\n  rpc Update(Note) returns (Note);\n  \
             rpc Watch(NoteId) returns (stream Note);\n}\n"
        ),
        "{rendered}"
    );
}

#[test]
fn a_package_mismatch_a_missing_type_or_a_taken_resource_name_fails_mounting() {
    let error = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount(
            "notes",
            GrpcRoutes::service("other.v1.Notes")
                .unary("Get", get)
                .with_state(notes()),
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("no contract for it"), "{error}");

    let error = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(ProtoContract::new("notes.v1").message::<NoteId>())
        .mount("notes", service(notes()))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("response type `Note`"),
        "{error}"
    );

    let error = adapter(notes())
        .mount(
            "notes",
            GrpcRoutes::service("notes.v1.Others")
                .unary("Get", get)
                .with_state(notes()),
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("mounted as `notes`"), "{error}");

    let error = GrpcAdapter::new("my-notes")
        .unwrap()
        .contract(contract())
        .mount(
            "notes",
            GrpcRoutes::service("notes.v1.Notes")
                .unary("Get", get)
                .unary("Get", get)
                .with_state(notes()),
        )
        .err()
        .unwrap();
    assert!(error.to_string().contains("twice"), "{error}");
}

#[test]
fn a_service_is_served_once_per_listener() {
    let (_stop, stopping) = watch::channel(false);
    let error = GrpcRouter::new(stopping)
        .adapter(adapter(notes()), 1024)
        .unwrap()
        .adapter(adapter(notes()), 1024)
        .err()
        .unwrap();
    assert!(error.to_string().contains("served twice"), "{error}");
}

#[allow(dead_code)]
fn _a_handler_may_return_a_grpc_error_of_its_own() -> GrpcError {
    Status::data_loss("x").into()
}
