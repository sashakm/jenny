//! End-to-end, against a real S3: boots [`build`](crate::build), the composition root
//! `main` serves, and drives it over HTTP.
//!
//! The bucket comes from `JENNY__OBJECTS__URL`, as `main` reads it, or else
//! `JENNY_TEST_S3_URL`, which CI's test job and `just test-objects` set for every
//! object-storage test; either way with the standard `AWS_*` variables for the endpoint
//! and credentials. With neither it prints "skipping" and passes, except under `CI`,
//! where it fails. The test works under a key prefix of its own, below the URL's, and
//! deletes everything under it at the end.

use std::collections::BTreeMap;

use jenny::objects::ObjectBlobs;
use jenny::port::Blobs;
use jenny::server::{ConfigSource, JennyServer, ServerArgs};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;
use uuid::Uuid;

/// The bucket (and prefix) to use, or `None` to skip.
fn bucket_url() -> Option<String> {
    for name in ["JENNY__OBJECTS__URL", "JENNY_TEST_S3_URL"] {
        if let Ok(url) = std::env::var(name) {
            return Some(url);
        }
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "JENNY__OBJECTS__URL or JENNY_TEST_S3_URL (with the AWS_* variables) must be set in CI"
    );
    eprintln!("skipping: neither JENNY__OBJECTS__URL nor JENNY_TEST_S3_URL is set");
    None
}

struct Api {
    client: Client,
    base: String,
}

impl Api {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn put(&self, name: &str, content_type: &str, bytes: &[u8]) -> Response {
        self.put_with(name, content_type, bytes, None).await
    }

    /// `PUT /api/files/{name}`, with one precondition header when `header` is given.
    async fn put_with(
        &self,
        name: &str,
        content_type: &str,
        bytes: &[u8],
        header: Option<(&str, &str)>,
    ) -> Response {
        let mut request = self
            .client
            .put(self.url(&format!("/api/files/{name}")))
            .header("content-type", content_type)
            .body(bytes.to_vec());
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        request.send().await.unwrap()
    }

    async fn get(&self, path: &str) -> Response {
        self.client.get(self.url(path)).send().await.unwrap()
    }

    /// The names a listing returns.
    async fn names(&self, query: &str) -> Vec<String> {
        let response = self.get(&format!("/api/files{query}")).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap().to_string())
            .collect()
    }
}

fn etag(response: &Response) -> String {
    response.headers()["etag"].to_str().unwrap().to_string()
}

/// A 412 as problem JSON.
async fn assert_precondition_failed(response: Response) {
    assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    let problem: Value = response.json().await.unwrap();
    assert_eq!(problem["status"], 412, "{problem}");
}

#[tokio::test]
async fn files_are_dropped_listed_fetched_and_taken_out_of_a_bucket() {
    let Some(url) = bucket_url() else { return };
    let url = format!(
        "{}/file-drop-{}",
        url.trim_end_matches('/'),
        Uuid::new_v4().simple()
    );
    // On a task of its own, so the prefix is emptied whether or not it panics.
    let outcome = tokio::spawn(the_folder(url.clone())).await;
    let cleaned = empty(&url).await;
    if let Err(failed) = outcome {
        // The test's own failure first; a failed cleanup would only hide it.
        if let Err(e) = cleaned {
            eprintln!("also failed to empty `{url}`: {e}");
        }
        std::panic::resume_unwind(failed.into_panic());
    }
    cleaned.unwrap();
}

/// Delete everything under `url`.
async fn empty(url: &str) -> anyhow::Result<()> {
    let leftovers = ObjectBlobs::from_url(url, &BTreeMap::new())?;
    for file in leftovers.list("").await? {
        leftovers.delete(&file.key).await?;
    }
    Ok(())
}

async fn the_folder(url: String) {
    let args = ServerArgs {
        address: Some("127.0.0.1:0".to_string()),
        config_path: Some(format!(
            "{}/../../examples/file-drop/config.yaml",
            env!("CARGO_MANIFEST_DIR")
        )),
        ..Default::default()
    };
    // `from_config` rather than `from_parsed_args`: no telemetry to install.
    let source = ConfigSource::load(&args).unwrap();
    let mut config = source.server_config(&args).unwrap();
    config.objects.url = Some(url);
    assert_eq!(
        config
            .objects
            .options
            .get("conditional_put")
            .map(String::as_str),
        Some("etag"),
        "config.yaml turns the conditional writes on"
    );
    let server = JennyServer::from_config(config, source, jenny::service!()).unwrap();
    let parts = crate::build(server).unwrap().bind().await.unwrap();
    let api = Api {
        client: Client::new(),
        base: format!("http://{}", parts.local_addr().unwrap()),
    };
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let response = api.get("/j/health/ready").await;
    assert_eq!(response.status(), StatusCode::OK);
    let ready: Value = response.json().await.unwrap();
    assert!(
        ready["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "objects" && check["status"] == "up"),
        "{ready}"
    );

    // --- upload and download: the same bytes, the same content type, an ETag ----------
    let png: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    let response = api.put("2026/q4/chart.png", "image/png", &png).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let uploaded_tag = etag(&response);
    assert!(uploaded_tag.starts_with('"'), "{uploaded_tag}");
    let uploaded: Value = response.json().await.unwrap();
    assert_eq!(uploaded["name"], "2026/q4/chart.png");
    assert_eq!(uploaded["size"], 4096);

    let response = api.get("/api/files/2026/q4/chart.png").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(response.headers()["content-disposition"], "attachment");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(etag(&response), uploaded_tag);
    assert_eq!(response.bytes().await.unwrap().as_ref(), png.as_slice());

    let response = api.get("/api/files/2026/missing.txt").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // --- If-None-Match: * creates, and never clobbers ----------------------------------
    let response = api
        .put_with(
            "2026/notes.md",
            "text/markdown",
            b"# first",
            Some(("if-none-match", "*")),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let notes_tag = etag(&response);
    let response = api
        .put_with(
            "2026/notes.md",
            "text/markdown",
            b"# clobbered",
            Some(("if-none-match", "*")),
        )
        .await;
    assert_precondition_failed(response).await;
    let response = api.get("/api/files/2026/notes.md").await;
    assert_eq!(response.text().await.unwrap(), "# first");

    // --- If-Match replaces what was read, and nothing newer ----------------------------
    let response = api
        .put_with(
            "2026/notes.md",
            "text/markdown",
            b"# second",
            Some(("if-match", &notes_tag)),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let second_tag = etag(&response);
    assert_ne!(second_tag, notes_tag);
    let response = api
        .put_with(
            "2026/notes.md",
            "text/markdown",
            b"# lost update",
            Some(("if-match", &notes_tag)),
        )
        .await;
    assert_precondition_failed(response).await;
    let response = api.get("/api/files/2026/notes.md").await;
    assert_eq!(etag(&response), second_tag);
    assert_eq!(response.text().await.unwrap(), "# second");
    // `If-Match: *`: any file of that name, but there must be one.
    let response = api
        .put_with(
            "2026/notes.md",
            "text/markdown",
            b"# third",
            Some(("if-match", "*")),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let third_tag = etag(&response);
    let response = api
        .put_with(
            "2026/nothing.md",
            "text/markdown",
            b"x",
            Some(("if-match", "*")),
        )
        .await;
    assert_precondition_failed(response).await;
    // On a file that is not there, and with a tag that can never match.
    let response = api
        .put_with(
            "2026/nothing.md",
            "text/markdown",
            b"x",
            Some(("if-match", &second_tag)),
        )
        .await;
    assert_precondition_failed(response).await;
    let response = api
        .put_with(
            "2026/notes.md",
            "text/markdown",
            b"x",
            Some(("if-match", "W/\"weak\"")),
        )
        .await;
    assert_precondition_failed(response).await;

    // --- an unconditional upload replaces --------------------------------------------
    let response = api.put("2026-old.txt", "text/plain", b"old").await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = api.put("2026-old.txt", "text/plain", b"older").await;
    assert_eq!(response.status(), StatusCode::OK);

    // --- listing by prefix: a folder, not a string prefix ------------------------------
    assert_eq!(
        api.names("").await,
        ["2026-old.txt", "2026/notes.md", "2026/q4/chart.png"]
    );
    assert_eq!(
        api.names("?prefix=2026").await,
        ["2026/notes.md", "2026/q4/chart.png"]
    );
    assert_eq!(api.names("?prefix=2026/q4/").await, ["2026/q4/chart.png"]);
    assert!(api.names("?prefix=2025").await.is_empty());
    let response = api.get("/api/files?prefix=2026").await;
    let listed: Value = response.json().await.unwrap();
    assert_eq!(listed["items"][0]["etag"], third_tag.as_str());
    assert_eq!(listed["items"][1]["size"], 4096);

    // --- a name that climbs out of the folder is refused -------------------------------
    // `%2F` keeps the client from resolving the `..` itself; the server decodes it.
    for name in [
        "2026%2F..%2F..%2Fsecret",
        "..%5Csecret",
        "%2Fetc%2Fpasswd",
        "a%2F%2Fb",
    ] {
        let response = api.put(name, "text/plain", b"x").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{name}");
        let problem: Value = response.json().await.unwrap();
        assert_eq!(problem["status"], 400, "{name}: {problem}");
    }
    let response = api.get("/api/files?prefix=..").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        api.names("").await.len(),
        3,
        "nothing written by a refused name"
    );

    // --- delete, and delete again -------------------------------------------------------
    for _ in 0..2 {
        let response = api
            .client
            .delete(api.url("/api/files/2026/q4/chart.png"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    let response = api.get("/api/files/2026/q4/chart.png").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(api.names("?prefix=2026").await, ["2026/notes.md"]);

    handle.shutdown();
    serving.await.unwrap().unwrap();
}
