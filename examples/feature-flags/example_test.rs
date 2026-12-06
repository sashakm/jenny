//! End-to-end, against a real NATS: boots [`build`](crate::build), the composition root
//! `main` serves, and drives it over HTTP, twice over in one test, as two replicas.
//!
//! The server comes from `JENNY__MESSAGING__NATS__URL`, as `main` reads it, or else
//! `JENNY_TEST_NATS_URL`, which CI's test job and `just test-nats` set for every NATS
//! test. With neither it prints "skipping" and passes, except under `CI`, where it
//! fails. Each test uses a namespace of its own, so its bucket, `<namespace>-flag`, is
//! its own, and deletes the bucket at the end.

use jenny::messaging::async_nats;
use jenny::server::{ConfigSource, JennyServer, ServerArgs, ServerHandle};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

/// The NATS to use, or `None` to skip.
fn nats_url() -> Option<String> {
    for name in ["JENNY__MESSAGING__NATS__URL", "JENNY_TEST_NATS_URL"] {
        if let Ok(url) = std::env::var(name) {
            return Some(url);
        }
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "JENNY__MESSAGING__NATS__URL or JENNY_TEST_NATS_URL must be set in CI"
    );
    eprintln!("skipping: neither JENNY__MESSAGING__NATS__URL nor JENNY_TEST_NATS_URL is set");
    None
}

/// One replica: the example's configuration, on `url`, under `namespace`.
struct Replica {
    client: Client,
    base: String,
    handle: ServerHandle,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Replica {
    async fn start(url: &str, namespace: &str) -> Self {
        let args = ServerArgs {
            address: Some("127.0.0.1:0".to_string()),
            config_path: Some(format!(
                "{}/../../examples/feature-flags/config.yaml",
                env!("CARGO_MANIFEST_DIR")
            )),
            ..Default::default()
        };
        // `from_config` rather than `from_parsed_args`: no telemetry, which a process
        // installs once and two replicas would both try to.
        let source = ConfigSource::load(&args).unwrap();
        let mut config = source.server_config(&args).unwrap();
        config.messaging.nats.url = Some(url.to_string());
        config.messaging.namespace = Some(namespace.to_string());
        let server = JennyServer::from_config(config, source, jenny::service!()).unwrap();
        let parts = crate::build(server).unwrap().bind().await.unwrap();
        let base = format!("http://{}", parts.local_addr().unwrap());
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());
        Self {
            client: Client::new(),
            base,
            handle,
            serving,
        }
    }

    async fn stop(self) {
        self.handle.shutdown();
        self.serving.await.unwrap().unwrap();
    }

    async fn get(&self, path: &str) -> (StatusCode, Option<String>, Value) {
        read(self.client.get(format!("{}{path}", self.base))).await
    }

    /// `PUT /api/flags/{name}`, with `If-Match` when `if_match` is given.
    async fn set(
        &self,
        name: &str,
        if_match: Option<&str>,
        body: Value,
    ) -> (StatusCode, Option<String>, Value) {
        let mut request = self
            .client
            .put(format!("{}/api/flags/{name}", self.base))
            .json(&body);
        if let Some(tag) = if_match {
            request = request.header("if-match", tag);
        }
        read(request).await
    }

    async fn greets_anew(&self, who: &str) -> bool {
        let (status, _, body) = self.get(&format!("/api/greeting?name={who}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["new"].as_bool().unwrap()
    }
}

/// Status, `ETag` and JSON body.
async fn read(request: reqwest::RequestBuilder) -> (StatusCode, Option<String>, Value) {
    let response = request.send().await.unwrap();
    let status = response.status();
    let etag = response
        .headers()
        .get("etag")
        .map(|v| v.to_str().unwrap().to_string());
    let body = response.json().await.unwrap_or(Value::Null);
    (status, etag, body)
}

/// Run `test` in a fresh namespace, then delete its bucket whether or not it panicked.
async fn in_namespace<F, Fut>(test: F)
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(url) = nats_url() else { return };
    let namespace = format!("flags-{}", Uuid::new_v4().simple());
    let outcome = tokio::spawn(test(url.clone(), namespace.clone())).await;
    // The runtime made the bucket in `bind`; a test that failed before that left none,
    // so a failed delete is reported, never a panic that would hide the test's own.
    match async_nats::connect(&url).await {
        Ok(client) => {
            let bucket = format!("{namespace}-flag");
            if let Err(e) = async_nats::jetstream::new(client)
                .delete_key_value(&bucket)
                .await
            {
                eprintln!("could not delete the bucket `{bucket}`: {e}");
            }
        }
        Err(e) => eprintln!("could not connect to delete the test's bucket: {e}"),
    }
    if let Err(failed) = outcome {
        std::panic::resume_unwind(failed.into_panic());
    }
}

#[tokio::test]
async fn flags_are_kept_in_a_nats_bucket_and_written_conditionally() {
    in_namespace(|url, namespace| async move {
        let api = Replica::start(&url, &namespace).await;

        let (status, _, ready) = api.get("/j/health/ready").await;
        assert_eq!(status, StatusCode::OK, "{ready}");
        assert!(
            ready["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| check["name"] == "nats" && check["status"] == "up"),
            "{ready}"
        );
        let (status, _, body) = api.get("/api/flags").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"], json!([]));
        let (status, _, _) = api.get("/api/flags/new-greeting").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // --- create, read, change ----------------------------------------------------
        let (status, etag, flag) = api
            .set("new-greeting", None, json!({ "enabled": true }))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{flag}");
        assert_eq!(etag.as_deref(), Some("\"1\""));
        assert_eq!(
            flag,
            json!({ "name": "new-greeting", "enabled": true, "rollout_percent": null })
        );
        let (status, etag, flag) = api.get("/api/flags/new-greeting").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(etag.as_deref(), Some("\"1\""));
        assert_eq!(flag["enabled"], true);

        let (status, etag, flag) = api
            .set(
                "new-greeting",
                Some("\"1\""),
                json!({ "enabled": true, "rollout_percent": 25 }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{flag}");
        assert_eq!(etag.as_deref(), Some("\"2\""));
        assert_eq!(flag["rollout_percent"], 25);

        // --- a stale If-Match is 412, and nothing is written --------------------------
        let response = api
            .client
            .put(format!("{}/api/flags/new-greeting", api.base))
            .header("if-match", "\"1\"")
            .json(&json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json"
        );
        let problem: Value = response.json().await.unwrap();
        assert_eq!(problem["status"], 412);
        let (_, etag, flag) = api.get("/api/flags/new-greeting").await;
        assert_eq!(etag.as_deref(), Some("\"2\""));
        assert_eq!(flag["enabled"], true);
        // If-Match on a flag that does not exist fails too, and creates nothing.
        let (status, _, problem) = api
            .set("dark-mode", Some("\"1\""), json!({ "enabled": true }))
            .await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{problem}");
        let (status, _, _) = api.get("/api/flags/dark-mode").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // --- the value objects' rules are 400 -------------------------------------------
        let (status, _, problem) = api.set("Dark.Mode", None, json!({ "enabled": true })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        let (status, _, problem) = api
            .set(
                "dark-mode",
                None,
                json!({ "enabled": true, "rollout_percent": 101 }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");

        // --- listing ------------------------------------------------------------------
        let (status, _, _) = api
            .set("dark-mode", None, json!({ "enabled": false }))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let names = |body: &Value| -> Vec<String> {
            body["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["name"].as_str().unwrap().to_string())
                .collect()
        };
        let (status, _, body) = api.get("/api/flags?sort=name").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(names(&body), ["dark-mode", "new-greeting"]);
        let (_, _, body) = api.get("/api/flags?filter=enabled:eq:true").await;
        assert_eq!(names(&body), ["new-greeting"]);

        // Each flag is one key of the namespace's bucket.
        let jetstream = async_nats::jetstream::new(async_nats::connect(&url).await.unwrap());
        let bucket = jetstream
            .get_key_value(format!("{namespace}-flag"))
            .await
            .unwrap();
        let stored = bucket.get("new-greeting").await.unwrap().unwrap();
        let stored: Value = serde_json::from_slice(&stored).unwrap();
        assert_eq!(stored["version"], 2);
        assert_eq!(stored["document"]["rollout"], 25);

        api.stop().await;
    })
    .await;
}

#[tokio::test]
async fn a_flag_flipped_through_one_replica_changes_what_the_other_answers() {
    in_namespace(|url, namespace| async move {
        let one = Replica::start(&url, &namespace).await;
        let other = Replica::start(&url, &namespace).await;

        assert!(!other.greets_anew("ada").await, "no flag yet");
        let (status, etag, _) = one
            .set("new-greeting", None, json!({ "enabled": true }))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(other.greets_anew("ada").await, "flipped on through `one`");
        let (_, _, greeting) = other.get("/api/greeting?name=ada").await;
        assert_eq!(greeting["greeting"], "Hey ada, welcome back!");

        // Off again through `other`, with the tag `one` was given: one bucket, one
        // version for both.
        let (status, _, _) = other
            .set("new-greeting", etag.as_deref(), json!({ "enabled": false }))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!one.greets_anew("ada").await, "flipped off through `other`");
        let (_, _, greeting) = one.get("/api/greeting?name=ada").await;
        assert_eq!(greeting["greeting"], "Hello, ada.");

        one.stop().await;
        other.stop().await;
    })
    .await;
}
