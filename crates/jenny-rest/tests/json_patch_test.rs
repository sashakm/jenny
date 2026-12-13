//! The JSON Patch mode, end to end: a real resource over an in-memory store, mounted on
//! a nested adapter, patched through the `PATCH` the adapter derives from its `GET` and
//! `PUT`.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::middleware::{self, Next};
use axum::response::Response;
use jenny_core::domain::{Aggregate, DomainError, DomainResult};
use jenny_core::memory::Memory;
use jenny_core::port::{Store, StoreExt};
use jenny_rest::Body as RestBody;
use jenny_rest::{
    ApiResult, IfMatch, JSON_PATCH_CONTENT_TYPE, Path, RestAdapter, RouteId, Routes, StatusCode,
    Versioned,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Note {
    id: u32,
    title: String,
    tags: Vec<String>,
    archived: bool,
}

impl Aggregate for Note {
    type Id = u32;
    const KIND: &'static str = "note";
    fn id(&self) -> u32 {
        self.id
    }
}

// Both are protobuf messages too, as `#[derive(Dto)]` makes a service's DTOs with
// `protobuf`, so that they are bodies with and without the feature.

/// What GET returns: everything, including fields PUT does not take.
#[derive(Serialize, prost::Message)]
struct NoteResponse {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(string, tag = "2")]
    title: String,
    #[prost(string, repeated, tag = "3")]
    tags: Vec<String>,
    #[prost(bool, tag = "4")]
    archived: bool,
}

/// What PUT takes. It accepts the GET representation and ignores `id` and `archived`.
#[derive(Deserialize, prost::Message)]
struct NoteRequest {
    #[prost(string, tag = "1")]
    title: String,
    #[serde(default)]
    #[prost(string, repeated, tag = "2")]
    tags: Vec<String>,
}

type Notes = Arc<dyn Store<Note>>;

async fn fetch(
    State(notes): State<Notes>,
    Path(id): Path<u32>,
) -> ApiResult<Versioned<RestBody<NoteResponse>>> {
    let note = notes.load(&id).await?;
    Ok(Versioned::new(
        note.version(),
        RestBody(NoteResponse {
            id: note.id,
            title: note.title.clone(),
            tags: note.tags.clone(),
            archived: note.archived,
        }),
    ))
}

async fn replace(
    State(notes): State<Notes>,
    Path(id): Path<u32>,
    IfMatch(expected): IfMatch,
    route: RouteId,
    RestBody(dto): RestBody<NoteRequest>,
) -> ApiResult<(StatusCode, [(&'static str, String); 1])> {
    if dto.title.trim().is_empty() {
        return Err(DomainError::invalid("title must not be empty").into());
    }
    notes
        .change(&id, |note| -> DomainResult<()> {
            note.title = dto.title;
            note.tags = dto.tags;
            Ok(())
        })
        .expecting(expected)
        .await?;
    // Which resource served it, to show a forwarded PUT still knows.
    Ok((
        StatusCode::NO_CONTENT,
        [("x-resource", route.urn().to_string())],
    ))
}

/// A resource-level layer, to show the derived PATCH reaches GET and PUT through it.
async fn stamp(request: axum::extract::Request, next: Next) -> Response {
    let method = request.method().clone();
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .append("x-layered", method.as_str().parse().unwrap());
    response
}

fn resource(notes: Notes) -> Routes {
    Routes::new("notes")
        .get("/notes/{id}", fetch)
        .put("/notes/{id}", replace)
        .layer(middleware::from_fn(stamp))
        .with_state(notes)
}

async fn service(json_patch: bool) -> (Router, Notes) {
    let notes: Notes = Arc::new(Memory::<Note>::new());
    notes
        .insert(Note {
            id: 1,
            title: "Shopping".into(),
            tags: vec!["home".into()],
            archived: false,
        })
        .await
        .unwrap();

    let mut adapter = RestAdapter::new("my-notes").unwrap();
    if json_patch {
        adapter = adapter.accept_json_patch().unwrap();
    }
    let router = adapter
        .mount(resource(notes.clone()))
        .unwrap()
        .into_router();
    (router, notes)
}

struct Reply {
    status: StatusCode,
    headers: http::HeaderMap,
    body: Value,
}

async fn send(router: &Router, request: http::Request<Body>) -> Reply {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

fn patch() -> http::request::Builder {
    http::Request::patch("/api/notes/1").header("content-type", JSON_PATCH_CONTENT_TYPE)
}

async fn patch_with(router: &Router, operations: Value) -> Reply {
    send(
        router,
        patch().body(Body::from(operations.to_string())).unwrap(),
    )
    .await
}

async fn get(router: &Router) -> Reply {
    send(
        router,
        http::Request::get("/api/notes/1")
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn a_patch_changes_what_it_names_and_nothing_else() {
    let (router, _) = service(true).await;
    assert_eq!(get(&router).await.headers["etag"], r#""1""#);

    let reply = patch_with(
        &router,
        json!([
            { "op": "replace", "path": "/title", "value": "Groceries" },
            { "op": "add", "path": "/tags/-", "value": "weekly" },
        ]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    // The PUT ran inside the resource, layers and URN included.
    assert_eq!(reply.headers["x-resource"], "urn:my-notes:notes");
    let layered: Vec<_> = reply.headers.get_all("x-layered").iter().collect();
    assert_eq!(layered, ["PUT"]);

    let after = get(&router).await;
    assert_eq!(after.body["title"], "Groceries");
    assert_eq!(after.body["tags"], json!(["home", "weekly"]));
    assert_eq!(after.body["archived"], false);
    assert_eq!(after.headers["etag"], r#""2""#);
}

#[tokio::test]
async fn a_patch_to_a_field_the_put_ignores_is_refused_rather_than_dropped() {
    let (router, notes) = service(true).await;

    for (path, value) in [
        ("/archived", json!(true)),
        ("/id", json!(7)),
        ("/invented", json!("x")),
    ] {
        let op = if path == "/invented" {
            "add"
        } else {
            "replace"
        };
        let reply = patch_with(&router, json!([{ "op": op, "path": path, "value": value }])).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert!(
            reply.body["detail"].as_str().unwrap().contains(path),
            "{path}: {}",
            reply.body["detail"]
        );
    }
    let note = notes.load(&1).await.unwrap();
    assert!(!note.archived);
    assert_eq!(note.version().get(), 1, "nothing was written");
}

// #250: the three rows of the issue's table, one test each.

#[tokio::test]
async fn replacing_a_field_the_put_ignores_is_unprocessable() {
    let (router, notes) = service(true).await;
    let reply = patch_with(
        &router,
        json!([{ "op": "replace", "path": "/archived", "value": true }]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body["detail"].as_str().unwrap().contains("/archived"));
    assert_eq!(notes.load(&1).await.unwrap().version().get(), 1);
}

#[tokio::test]
async fn removing_a_field_the_put_ignores_is_unprocessable() {
    let (router, notes) = service(true).await;
    let reply = patch_with(&router, json!([{ "op": "remove", "path": "/archived" }])).await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    assert!(
        reply.body["detail"].as_str().unwrap().contains("/archived"),
        "{}",
        reply.body["detail"]
    );
    assert_eq!(notes.load(&1).await.unwrap().version().get(), 1);
    assert_eq!(get(&router).await.body["archived"], false);
}

#[tokio::test]
async fn replacing_the_document_with_an_array_is_unprocessable() {
    let (router, notes) = service(true).await;
    let reply = patch_with(
        &router,
        json!([{ "op": "replace", "path": "", "value": ["milk"] }]),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    assert!(
        reply.body["detail"].as_str().unwrap().contains("an array"),
        "{}",
        reply.body["detail"]
    );
    assert_eq!(notes.load(&1).await.unwrap().version().get(), 1);
}

#[tokio::test]
async fn replacing_the_document_with_an_object_lacking_an_ignored_field_is_unprocessable() {
    let (router, notes) = service(true).await;
    // Every field `PUT` reads, but without `id` and `archived`: a removal of both.
    let reply = patch_with(
        &router,
        json!([{ "op": "replace", "path": "", "value": { "title": "Groceries", "tags": [] } }]),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    let detail = reply.body["detail"].as_str().unwrap();
    assert!(
        detail.contains("/id") || detail.contains("/archived"),
        "{detail}"
    );
    assert_eq!(notes.load(&1).await.unwrap().version().get(), 1);
}

/// A resource with a nested object whose `PUT` ignores one of its fields: replacing or
/// nulling that object is a change to the ignored field inside it (#250).
mod nested {
    use std::sync::Mutex;

    use super::*;

    #[derive(Clone, Serialize, prost::Message)]
    struct AuthorShown {
        #[prost(string, tag = "1")]
        name: String,
        #[prost(string, tag = "2")]
        email: String,
    }

    #[derive(Serialize, prost::Message)]
    struct Shown {
        #[prost(string, tag = "1")]
        title: String,
        #[prost(message, optional, tag = "2")]
        author: Option<AuthorShown>,
    }

    #[derive(Deserialize, prost::Message)]
    struct Author {
        #[prost(string, tag = "1")]
        name: String,
    }

    /// Takes the author's name, and ignores the `email` the `GET` shows.
    #[derive(Deserialize, prost::Message)]
    struct Taken {
        #[prost(string, tag = "1")]
        title: String,
        #[prost(message, optional, tag = "2")]
        author: Option<Author>,
    }

    type Doc = Arc<Mutex<(String, Option<AuthorShown>)>>;

    async fn fetch(State(doc): State<Doc>) -> RestBody<Shown> {
        let (title, author) = doc.lock().unwrap().clone();
        RestBody(Shown { title, author })
    }

    async fn replace(State(doc): State<Doc>, RestBody(taken): RestBody<Taken>) -> StatusCode {
        let mut doc = doc.lock().unwrap();
        let email = doc.1.as_ref().map(|a| a.email.clone()).unwrap_or_default();
        *doc = (
            taken.title,
            taken.author.map(|a| AuthorShown {
                name: a.name,
                email,
            }),
        );
        StatusCode::NO_CONTENT
    }

    fn service() -> (Router, Doc) {
        let doc: Doc = Arc::new(Mutex::new((
            "Shopping".into(),
            Some(AuthorShown {
                name: "Ada".into(),
                email: "ada@example.com".into(),
            }),
        )));
        let routes = Routes::new("notes")
            .get("/notes/{id}", fetch)
            .put("/notes/{id}", replace)
            .with_state(doc.clone());
        let router = RestAdapter::new("my-notes")
            .unwrap()
            .accept_json_patch()
            .unwrap()
            .mount(routes)
            .unwrap()
            .into_router();
        (router, doc)
    }

    #[tokio::test]
    async fn a_field_beside_the_ignored_one_patches() {
        let (router, doc) = service();
        let reply = patch_with(
            &router,
            json!([{ "op": "replace", "path": "/author/name", "value": "Grace" }]),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        assert_eq!(doc.lock().unwrap().1.as_ref().unwrap().name, "Grace");
    }

    #[tokio::test]
    async fn an_object_holding_an_ignored_field_cannot_be_nulled_removed_or_reshaped() {
        let (router, doc) = service();
        for operation in [
            json!({ "op": "replace", "path": "/author", "value": null }),
            json!({ "op": "remove", "path": "/author" }),
            json!({ "op": "remove", "path": "/author/email" }),
            json!({ "op": "replace", "path": "/author", "value": ["Grace"] }),
            json!({ "op": "replace", "path": "/author", "value": { "name": "Grace" } }),
        ] {
            let reply = patch_with(&router, json!([operation])).await;
            assert_eq!(
                reply.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{operation}: {}",
                reply.body
            );
            assert!(
                reply.body["detail"].as_str().unwrap().contains("/author"),
                "{operation}: {}",
                reply.body["detail"]
            );
        }
        assert_eq!(doc.lock().unwrap().1.as_ref().unwrap().name, "Ada");
    }
}

/// A resource whose `PUT` reads everything its `GET` returns: nothing is ignored, on
/// either side of a patch.
mod whole {
    use super::*;

    #[derive(Serialize, prost::Message)]
    struct Shown {
        #[prost(string, tag = "1")]
        title: String,
        #[prost(string, repeated, tag = "2")]
        tags: Vec<String>,
    }

    async fn fetch(
        State(notes): State<Notes>,
        Path(id): Path<u32>,
    ) -> ApiResult<Versioned<RestBody<Shown>>> {
        let note = notes.load(&id).await?;
        Ok(Versioned::new(
            note.version(),
            RestBody(Shown {
                title: note.title.clone(),
                tags: note.tags.clone(),
            }),
        ))
    }

    async fn service() -> (Router, Notes) {
        let (_, notes) = super::service(false).await;
        let routes = Routes::new("notes")
            .get("/notes/{id}", fetch)
            .put("/notes/{id}", replace)
            .with_state(notes.clone());
        let router = RestAdapter::new("my-notes")
            .unwrap()
            .accept_json_patch()
            .unwrap()
            .mount(routes)
            .unwrap()
            .into_router();
        (router, notes)
    }

    #[tokio::test]
    async fn a_put_that_reads_the_whole_representation_patches_freely() {
        let (router, notes) = service().await;

        let reply = patch_with(&router, json!([{ "op": "remove", "path": "/tags" }])).await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        assert!(notes.load(&1).await.unwrap().tags.is_empty());

        let reply = patch_with(
            &router,
            json!([{ "op": "replace", "path": "", "value": { "title": "Groceries", "tags": ["x"] } }]),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
        let note = notes.load(&1).await.unwrap();
        assert_eq!(
            (note.title.as_str(), note.tags.as_slice()),
            ("Groceries", &["x".to_string()][..])
        );
    }

    #[tokio::test]
    async fn its_document_still_cannot_become_an_array_or_a_scalar() {
        let (router, notes) = service().await;
        for value in [json!(["Groceries", ["x"]]), json!("Groceries"), json!(null)] {
            let reply = patch_with(
                &router,
                json!([{ "op": "replace", "path": "", "value": value }]),
            )
            .await;
            assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        }
        assert_eq!(notes.load(&1).await.unwrap().version().get(), 1);
    }
}

#[tokio::test]
async fn a_patch_that_cannot_apply_is_unprocessable_and_a_failed_test_is_a_conflict() {
    let (router, _) = service(true).await;

    let reply = patch_with(
        &router,
        json!([{ "op": "replace", "path": "/nope/deeper", "value": 1 }]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body["type"], "urn:jenny:problem:unprocessable");

    let reply = patch_with(
        &router,
        json!([
            { "op": "test", "path": "/title", "value": "Not the title" },
            { "op": "replace", "path": "/title", "value": "Groceries" },
        ]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(get(&router).await.body["title"], "Shopping");
}

#[tokio::test]
async fn a_patch_that_fails_after_moving_a_value_up_changes_nothing() {
    let (router, _) = service(true).await;

    let reply = patch_with(
        &router,
        json!([
            { "op": "move", "from": "/title", "path": "" },
            { "op": "remove", "path": "/title" },
        ]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body["type"], "urn:jenny:problem:unprocessable");
    assert_eq!(get(&router).await.body["title"], "Shopping");
}

#[tokio::test]
async fn the_puts_own_validation_still_applies() {
    let (router, _) = service(true).await;
    let reply = patch_with(
        &router,
        json!([{ "op": "replace", "path": "/title", "value": "  " }]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    let reply = patch_with(
        &router,
        json!([{ "op": "replace", "path": "/title", "value": 5 }]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn if_match_is_checked_against_the_current_version() {
    let (router, _) = service(true).await;
    let rename = json!([{ "op": "replace", "path": "/title", "value": "Groceries" }]);
    let conditional = |tag: &str| {
        patch()
            .header("if-match", tag)
            .body(Body::from(rename.to_string()))
            .unwrap()
    };

    let stale = send(&router, conditional(r#""7""#)).await;
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(stale.body["type"], "urn:jenny:problem:precondition-failed");

    let current = send(&router, conditional(r#""1""#)).await;
    assert_eq!(current.status, StatusCode::NO_CONTENT);

    // The version moved on, so the same precondition now fails.
    let again = send(&router, conditional(r#""1""#)).await;
    assert_eq!(again.status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn a_put_with_a_stale_if_match_is_refused_by_the_store() {
    let (router, _) = service(true).await;
    let put = |tag: &str| {
        http::Request::put("/api/notes/1")
            .header("content-type", "application/json")
            .header("if-match", tag)
            .body(Body::from(json!({ "title": "Groceries" }).to_string()))
            .unwrap()
    };
    assert_eq!(
        send(&router, put(r#""9""#)).await.status,
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        send(&router, put(r#""1""#)).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn only_json_patch_documents_are_accepted() {
    let (router, _) = service(true).await;

    let wrong_type = send(
        &router,
        http::Request::patch("/api/notes/1")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"title":"x"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(wrong_type.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(wrong_type.headers["accept-patch"], JSON_PATCH_CONTENT_TYPE);

    let malformed = send(
        &router,
        http::Request::patch("/api/notes/1")
            .header("content-type", JSON_PATCH_CONTENT_TYPE)
            .body(Body::from(r#"{"op":"replace"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);

    // JSON Patch stays JSON: a protobuf body is no patch, with the feature or without.
    let protobuf = send(
        &router,
        http::Request::patch("/api/notes/1")
            .header("content-type", "application/protobuf")
            .body(Body::from(vec![0x0a, 0x01, b'x']))
            .unwrap(),
    )
    .await;
    assert_eq!(protobuf.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(protobuf.headers["accept-patch"], JSON_PATCH_CONTENT_TYPE);
}

/// The GET a patch reads is JSON whatever the client accepts, and what the client
/// accepts still decides the PATCH's own response.
#[tokio::test]
async fn a_patch_reads_json_whatever_the_client_accepts() {
    let (router, _) = service(true).await;

    for accept in ["application/protobuf", "text/html", "application/json"] {
        let reply = send(
            &router,
            patch()
                .header("accept", accept)
                .body(Body::from(
                    json!([{ "op": "replace", "path": "/archived", "value": true }]).to_string(),
                ))
                .unwrap(),
        )
        .await;
        // The 422 shows the patch was applied to the JSON representation and checked.
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{accept}");
        assert_eq!(
            reply.headers["content-type"], "application/problem+json",
            "{accept}"
        );
    }

    let reply = send(
        &router,
        patch()
            .header("accept", "application/protobuf")
            .body(Body::from(
                json!([{ "op": "replace", "path": "/title", "value": "Groceries" }]).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(get(&router).await.body["title"], "Groceries");
}

#[tokio::test]
async fn a_resource_that_is_not_json_takes_no_patch() {
    async fn download() -> ([(&'static str, &'static str); 1], &'static [u8]) {
        ([("content-type", "image/png")], b"\x89PNG")
    }
    async fn upload(body: axum::body::Bytes) -> StatusCode {
        assert!(!body.is_empty());
        StatusCode::NO_CONTENT
    }
    let router = RestAdapter::new("my-notes")
        .unwrap()
        .accept_json_patch()
        .unwrap()
        .mount(
            Routes::new("avatars")
                .get("/avatars/{id}", download)
                .put("/avatars/{id}", upload),
        )
        .unwrap()
        .into_router();

    let reply = send(
        &router,
        http::Request::patch("/api/avatars/1")
            .header("content-type", JSON_PATCH_CONTENT_TYPE)
            .body(Body::from(r#"[{"op":"replace","path":"/x","value":1}]"#))
            .unwrap(),
    )
    .await;
    // A client error, not the server's: and no `Accept-Patch`, since no format applies.
    assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(!reply.headers.contains_key("accept-patch"));
}

#[tokio::test]
async fn patching_something_absent_is_whatever_get_says() {
    let (router, _) = service(true).await;
    let reply = send(
        &router,
        http::Request::patch("/api/notes/42")
            .header("content-type", JSON_PATCH_CONTENT_TYPE)
            .body(Body::from("[]"))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn without_the_mode_patch_is_not_allowed() {
    let (router, _) = service(false).await;
    let reply = patch_with(
        &router,
        json!([{ "op": "replace", "path": "/title", "value": "Groceries" }]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn a_resource_with_its_own_patch_keeps_it() {
    let routes: Routes = Routes::new("notes")
        .get("/notes/{id}", || async {
            axum::Json(json!({ "title": "t" }))
        })
        .put("/notes/{id}", || async { StatusCode::NO_CONTENT })
        .patch("/notes/{id}", || async { StatusCode::ACCEPTED });
    let router = RestAdapter::new("my-notes")
        .unwrap()
        .accept_json_patch()
        .unwrap()
        .mount(routes)
        .unwrap()
        .into_router();

    let reply = patch_with(&router, json!([])).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
}

#[test]
fn the_mode_must_be_chosen_before_mounting() {
    let routes: Routes = Routes::new("notes").get("/notes", || async { "[]" });
    let mounted = RestAdapter::new("my-notes").unwrap().mount(routes).unwrap();
    let err = mounted.accept_json_patch().err().unwrap();
    assert!(err.to_string().contains("before mount()"), "{err}");
}

#[tokio::test]
async fn the_derived_patch_is_listed_with_the_resource() {
    let notes: Notes = Arc::new(Memory::<Note>::new());
    let adapter = RestAdapter::new("my-notes")
        .unwrap()
        .accept_json_patch()
        .unwrap()
        .mount(resource(notes))
        .unwrap();
    let endpoints: Vec<String> = adapter.resources()[0]
        .endpoints()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert!(
        endpoints.contains(&"PATCH /notes/{id}".to_string()),
        "{endpoints:?}"
    );
}
