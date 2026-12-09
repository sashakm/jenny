//! End-to-end tests against a real Keycloak with `keycloak/realm.json` imported: each
//! boots the real service through [`build`](crate::build), on port `0`, and drives it
//! over HTTP with tokens Keycloak issues through the password grant (dev only).
//!
//! The realm comes from `JENNY_TEST_KEYCLOAK_ISSUER`
//! (`http://127.0.0.1:<port>/realms/identity`), which `just test-identity` sets after
//! starting Keycloak. Unset, each test prints "skipping" and passes, except under `CI`,
//! where it fails. Profiles, revoked keys and reports are in memory, so every test has
//! its own.

use std::path::PathBuf;
use std::time::Duration;

use jenny::server::keys::{Command, KeysCommand, MintArgs};
use jenny::server::{ConfigSource, JennyServer, ServerArgs, ServerHandle};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

/// The realm's issuer, or `None` to skip.
fn issuer() -> Option<String> {
    if let Ok(issuer) = std::env::var("JENNY_TEST_KEYCLOAK_ISSUER") {
        return Some(issuer.trim_end_matches('/').to_string());
    }
    assert!(
        std::env::var_os("CI").is_none(),
        "JENNY_TEST_KEYCLOAK_ISSUER must be set in CI (`just test-identity` sets it)"
    );
    eprintln!("skipping: JENNY_TEST_KEYCLOAK_ISSUER is not set (`just test-identity` sets it)");
    None
}

/// An access token from the realm, through the password grant: what README.md's `curl`
/// does. Each client's secret is `<client>-dev-secret` (realm.json).
async fn token(issuer: &str, client: &str, user: &str, password: &str) -> String {
    let body = format!(
        "grant_type=password&client_id={client}&client_secret={client}-dev-secret\
         &username={user}&password={password}&scope=openid"
    );
    let response = Client::new()
        .post(format!("{issuer}/protocol/openid-connect/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{client} as {user}");
    let answer: Value = response.json().await.unwrap();
    answer["access_token"].as_str().unwrap().to_string()
}

async fn alice(issuer: &str) -> String {
    token(issuer, "reports", "alice", "Alice-dev-1").await
}

async fn bob(issuer: &str) -> String {
    token(issuer, "reports", "bob", "Bob-dev-1").await
}

/// How a request authenticates.
#[derive(Clone, Copy)]
enum As<'a> {
    Nobody,
    Bearer(&'a str),
    ApiKey(&'a str),
}

/// A running service and the configuration it read.
struct Service {
    client: Client,
    base: String,
    args: ServerArgs,
    dir: PathBuf,
    sync_job: std::sync::Arc<dyn jenny::port::Profiles>,
    /// The signing keys, to read what a key carries.
    keys: std::sync::Arc<jenny::security::authentication::signed_key::SignedKeys>,
    handle: ServerHandle,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Service {
    /// Boot it with the example's configuration, pointed at `issuer`, and with short
    /// caches: profiles kept 3 s, the revocation list re-read every second.
    async fn boot(issuer: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("identity-example-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = env!("CARGO_MANIFEST_DIR");
        let config = dir.join("config.yaml");
        std::fs::write(
            &config,
            format!(
                "service_name: identity\n\
                 security:\n\
                 \x20 signed_keys:\n\
                 \x20   keys:\n\
                 \x20     - kid: example-1\n\
                 \x20       path: {manifest}/../../docs/data/test-keys/ed25519.pem\n\
                 \x20   revocation: {{ store: memory, refresh_interval: 1s }}\n\
                 \x20 policies:\n\
                 \x20   files: [{manifest}/../../examples/identity/policies/]\n\
                 \x20   schema: {manifest}/../../examples/identity/policies/schema.cedarschema\n\
                 \x20 identity:\n\
                 \x20   attributes:\n\
                 \x20     roles: {{ type: {{ set: string }}, from: [{{ claim: roles }}] }}\n\
                 \x20     department: {{ type: string, from: [{{ claim: department }}] }}\n\
                 \x20     email: {{ type: string, from: [{{ claim: email, if: email_verified }}] }}\n\
                 \x20     office: {{ type: string, from: [{{ userinfo: office }}] }}\n\
                 \x20     display_name: {{ type: string, user_editable: true, on_api_key: reread }}\n\
                 \x20     timezone: {{ type: string, user_editable: true }}\n\
                 \x20   profiles: {{ cache_ttl: 3s }}\n\
                 \x20   userinfo:\n\
                 \x20     url: {issuer}/protocol/openid-connect/userinfo\n\
                 \x20   introspection:\n\
                 \x20     url: {issuer}/protocol/openid-connect/token/introspect\n\
                 \x20     client_id: reports\n\
                 \x20     client_secret: reports-dev-secret\n\
                 \x20     valid_audience: [reports]\n\
                 \x20     valid_authorizing_parties: [reports, reports-cli]\n\
                 applications:\n\
                 \x20 reports:\n\
                 \x20   authentication:\n\
                 \x20     issuer: [{issuer}]\n\
                 \x20     jwks_url: {issuer}/protocol/openid-connect/certs\n\
                 \x20     valid_audience: [reports]\n",
            ),
        )
        .unwrap();
        let args = ServerArgs {
            address: Some("127.0.0.1:0".to_string()),
            config_path: Some(config.display().to_string()),
            // Nothing from a `JENNY__…` variable set for another test.
            env_prefix: Some("IDENTITY_EXAMPLE".to_string()),
            ..Default::default()
        };
        // `from_config` rather than `from_parsed_args`, which installs the process's
        // telemetry: the tests beside this one boot services too.
        let source = ConfigSource::load(&args).unwrap();
        let server_config = source.server_config(&args).unwrap();
        let server = JennyServer::from_config(server_config, source, jenny::service!()).unwrap();
        let keys = server.signed_keys().expect("security.signed_keys");
        let server = crate::build(server).unwrap();
        // What a sync job, or another replica, holds: the store itself, past this
        // process's cache.
        let sync_job = server.profiles().expect("wired by build").inner().clone();
        let parts = server.bind().await.unwrap();
        let base = format!("http://{}", parts.local_addr().unwrap());
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());
        Self {
            client: Client::new(),
            base,
            args,
            dir,
            sync_job,
            keys,
            handle,
            serving,
        }
    }

    async fn stop(self) {
        self.handle.shutdown();
        self.serving.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    async fn send(
        &self,
        who: As<'_>,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        request = match who {
            As::Nobody => request,
            As::Bearer(token) => request.header("authorization", format!("Bearer {token}")),
            As::ApiKey(key) => request.header("authorization", format!("ApiKey {key}")),
        };
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, who: As<'_>, path: &str) -> (StatusCode, Value) {
        self.send(who, Method::GET, path, None).await
    }

    async fn post(&self, who: As<'_>, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(who, Method::POST, path, Some(body)).await
    }

    async fn patch_profile(&self, who: As<'_>, body: Value) -> (StatusCode, Value) {
        self.send(who, Method::PATCH, "/j/me/profile", Some(body))
            .await
    }

    /// File a report in `department`; the status and the answer.
    async fn file(&self, who: As<'_>, department: &str, title: &str) -> (StatusCode, Value) {
        self.post(
            who,
            &format!("/api/departments/{department}/reports"),
            json!({ "title": title }),
        )
        .await
    }

    /// A key minted offline, as `identity keys mint --owner <owner> --attr …` mints it.
    fn operator_key(&self, owner: &str, attributes: Vec<(String, Value)>) -> String {
        let mint = Command::Keys(KeysCommand::Mint(MintArgs {
            owner: owner.into(),
            scopes: vec![],
            actions: vec![],
            expires: Duration::from_secs(600),
            attributes,
        }));
        jenny::server::keys::run(&mint, &self.args, &jenny::service!()).unwrap()
    }
}

/// Steps 1 and 2: a token from the realm authenticates, and becomes a principal with the
/// declared attributes only, `office` from `userinfo`. No token, a token that is not
/// one, or one Keycloak issued to another client is 401.
#[tokio::test]
async fn a_token_from_the_realm_becomes_a_principal_with_the_declared_attributes() {
    let Some(issuer) = issuer() else { return };
    let svc = Service::boot(&issuer).await;
    let alice = alice(&issuer).await;

    let (code, me) = svc.get(As::Bearer(&alice), "/api/me").await;
    assert_eq!(code, StatusCode::OK, "{me}");
    assert_eq!(me["credential"], "jwt");
    assert_eq!(me["attributes"]["roles"], json!(["admin"]));
    assert_eq!(me["attributes"]["department"], "finance");
    assert_eq!(me["attributes"]["email"], "alice@example.com");
    // Not in the token: Keycloak's userinfo endpoint answered it.
    assert_eq!(me["attributes"]["office"], "Berlin");
    // Every other claim was dropped: only the declared attributes reach Cedar.
    let names: Vec<&str> = me["attributes"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(names, ["department", "email", "office", "roles"], "{me}");
    assert_eq!(me["claimed"], json!({}));

    // Refused: no token; a bearer value that is no JWT (introspected, and inactive);
    // a token Keycloak issued for `other-service`, not for `reports`.
    assert_eq!(
        svc.get(As::Nobody, "/api/me").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        svc.get(As::Bearer("not-a-token"), "/api/me").await.0,
        StatusCode::UNAUTHORIZED
    );
    let other = token(&issuer, "other-service", "alice", "Alice-dev-1").await;
    assert_eq!(
        svc.get(As::Bearer(&other), "/api/me").await.0,
        StatusCode::UNAUTHORIZED
    );
    svc.stop().await;
}

/// An expired token is 401. `reports-short-lived`'s tokens live one second, and jenny
/// allows 60 s of clock skew past `exp`, so this test waits a minute; the others run
/// beside it.
#[tokio::test]
async fn an_expired_token_is_refused() {
    let Some(issuer) = issuer() else { return };
    let svc = Service::boot(&issuer).await;
    let short = token(&issuer, "reports-short-lived", "bob", "Bob-dev-1").await;
    assert_eq!(
        svc.get(As::Bearer(&short), "/api/me").await.0,
        StatusCode::OK
    );
    tokio::time::sleep(Duration::from_secs(63)).await;
    assert_eq!(
        svc.get(As::Bearer(&short), "/api/me").await.0,
        StatusCode::UNAUTHORIZED
    );
    svc.stop().await;
}

/// Step 3: the policies decide on the trusted `department`, from the token. Bob, in
/// engineering, does not read finance's reports; he cannot set a department of his own
/// (422), and a key that carries `department` only as a claimed value is denied where
/// one carrying it as an attribute is allowed. Alice, an admin, reads every department.
#[tokio::test]
async fn trusted_attributes_decide_and_a_claimed_one_of_the_same_name_does_not() {
    let Some(issuer) = issuer() else { return };
    let svc = Service::boot(&issuer).await;
    let (alice, bob) = (alice(&issuer).await, bob(&issuer).await);

    let (code, _) = svc
        .patch_profile(As::Bearer(&alice), json!({ "display_name": "Alice" }))
        .await;
    assert_eq!(code, StatusCode::OK);
    let (code, report) = svc
        .file(As::Bearer(&alice), "finance", "Q3 travel costs")
        .await;
    assert_eq!(code, StatusCode::CREATED, "{report}");
    let report = format!("/api/reports/{}", report["id"].as_str().unwrap());

    // Bob's department is engineering.
    let finance = "/api/departments/finance/reports";
    assert_eq!(
        svc.get(As::Bearer(&bob), finance).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.get(As::Bearer(&bob), &report).await.0,
        StatusCode::FORBIDDEN
    );
    let (code, listed) = svc
        .get(As::Bearer(&bob), "/api/departments/engineering/reports")
        .await;
    assert_eq!((code, listed), (StatusCode::OK, json!({ "items": [] })));
    // Nor may he file in finance, even with a display name.
    let (code, _) = svc
        .patch_profile(As::Bearer(&bob), json!({ "display_name": "Bob" }))
        .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        svc.file(As::Bearer(&bob), "finance", "Mine now").await.0,
        StatusCode::FORBIDDEN
    );

    // He cannot claim finance: `department` is not his to set.
    let (code, refused) = svc
        .patch_profile(As::Bearer(&bob), json!({ "department": "finance" }))
        .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["errors"][0]["field"], "department", "{refused}");
    assert_eq!(
        svc.get(As::Bearer(&bob), finance).await.0,
        StatusCode::FORBIDDEN
    );

    // A key carrying `department` as a claimed value: it never becomes the attribute.
    let claimed = svc.operator_key(
        "mallory",
        vec![("claimed".into(), json!({ "department": "finance" }))],
    );
    // The key does carry it, as a claimed value...
    let carried = svc.keys.verify_ignoring_revocation(&claimed).unwrap();
    assert_eq!(carried.attrs["claimed"], json!({ "department": "finance" }));
    // ...which reaches neither the attributes nor, as `department` is not
    // `user_editable`, the claimed values Cedar sees.
    let (_, me) = svc.get(As::ApiKey(&claimed), "/api/me").await;
    assert!(me["attributes"].get("department").is_none(), "{me}");
    assert!(me["claimed"].get("department").is_none(), "{me}");
    assert_eq!(
        svc.get(As::ApiKey(&claimed), finance).await.0,
        StatusCode::FORBIDDEN
    );
    // The same value as an attribute, which only whoever holds the signing key can put
    // there, is trusted.
    let trusted = svc.operator_key("auditor", vec![("department".into(), json!("finance"))]);
    assert_eq!(
        svc.get(As::ApiKey(&trusted), finance).await.0,
        StatusCode::OK
    );

    // Alice is an admin: she reads engineering's reports too.
    assert_eq!(
        svc.get(As::Bearer(&alice), "/api/departments/engineering/reports")
            .await
            .0,
        StatusCode::OK
    );
    svc.stop().await;
}

/// Step 4: Alice reads and sets her own profile. Filing a report needs a display name
/// (`signed-reports`): refused without one, allowed at once after her `PATCH` (the write
/// went through this replica's cache), and refused again once a write past the cache
/// (another replica, a sync job) has outlived `cache_ttl`.
#[tokio::test]
async fn a_profile_value_decides_and_its_change_is_seen_within_the_cache_ttl() {
    let Some(issuer) = issuer() else { return };
    let svc = Service::boot(&issuer).await;
    let alice = alice(&issuer).await;

    let (code, profile) = svc.get(As::Bearer(&alice), "/j/me/profile").await;
    assert_eq!((code, profile), (StatusCode::OK, json!({})));
    assert_eq!(
        svc.file(As::Bearer(&alice), "finance", "Unsigned").await.0,
        StatusCode::FORBIDDEN
    );

    let (code, profile) = svc
        .patch_profile(
            As::Bearer(&alice),
            json!({ "display_name": "Alice D.", "timezone": "Europe/Berlin" }),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{profile}");
    assert_eq!(
        profile,
        json!({ "display_name": "Alice D.", "timezone": "Europe/Berlin" })
    );
    let (code, report) = svc.file(As::Bearer(&alice), "finance", "Signed").await;
    assert_eq!(code, StatusCode::CREATED, "{report}");
    assert_eq!(report["author_name"], "Alice D.");
    let (_, me) = svc.get(As::Bearer(&alice), "/api/me").await;
    assert_eq!(me["claimed"]["timezone"], "Europe/Berlin");
    assert!(me["attributes"].get("display_name").is_none(), "{me}");

    // Neither the trusted department nor an undeclared name is hers to write.
    for refused in [
        json!({ "department": "sales" }),
        json!({ "nickname": "Al" }),
    ] {
        let (code, body) = svc.patch_profile(As::Bearer(&alice), refused).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // A write past this replica's cache: the store itself, as another replica's PATCH
    // or a sync job would write it. This replica still has the name cached, and sees
    // the change once `cache_ttl` (3 s here) has passed.
    let id = me["id"].as_str().unwrap();
    let stored = svc.sync_job.load(id).await.unwrap().unwrap();
    let version = stored.version();
    let mut profile = stored.into_inner();
    profile.set_claimed("display_name", Value::Null);
    svc.sync_job.save(profile, Some(version)).await.unwrap();
    let (code, body) = svc
        .file(As::Bearer(&alice), "finance", "Still cached")
        .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    tokio::time::sleep(Duration::from_millis(3100)).await;
    assert_eq!(
        svc.file(As::Bearer(&alice), "finance", "Unsigned again")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    svc.stop().await;
}

/// Introspection: `reports-cli` signs its access tokens with ES512, which this service
/// cannot read as a JWS, so to it they are opaque. Keycloak's introspection endpoint
/// vouches for them, and its answer acts as the token's claims.
///
/// This leans on jsonwebtoken having no `ES512`: should it gain one, the header decodes,
/// the token is no longer introspected, and `credential` here stops being
/// `opaque_token`. The realm would then need another way to make a token opaque.
#[tokio::test]
async fn a_token_the_service_cannot_read_is_accepted_through_introspection() {
    let Some(issuer) = issuer() else { return };
    let svc = Service::boot(&issuer).await;
    let opaque = token(&issuer, "reports-cli", "bob", "Bob-dev-1").await;

    let (code, me) = svc.get(As::Bearer(&opaque), "/api/me").await;
    assert_eq!(code, StatusCode::OK, "{me}");
    assert_eq!(me["credential"], "opaque_token");
    assert_eq!(me["attributes"]["department"], "engineering");
    assert_eq!(me["attributes"]["office"], "Lisbon");
    assert_eq!(
        svc.get(As::Bearer(&opaque), "/api/departments/engineering/reports")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        svc.get(As::Bearer(&opaque), "/api/departments/finance/reports")
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // other-cli's token names `reports` as its audience, so Keycloak vouches for it,
    // but other-cli is not an authorizing party `reports` accepts: jenny refuses it.
    let foreign = token(&issuer, "other-cli", "bob", "Bob-dev-1").await;
    let answer: Value = Client::new()
        .post(format!("{issuer}/protocol/openid-connect/token/introspect"))
        .basic_auth("reports", Some("reports-dev-secret"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("token={foreign}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answer["active"], true, "{answer}");
    assert_eq!(answer["azp"], "other-cli", "{answer}");
    let (code, body) = svc.get(As::Bearer(&foreign), "/api/me").await;
    assert_eq!(code, StatusCode::UNAUTHORIZED, "{body}");
    svc.stop().await;
}

/// Steps 5 and 6: Alice, logged in through Keycloak, mints a key for a script that may
/// only `read-report`. It reads with nothing but itself, is denied everything else, cannot
/// mint another, and is refused once she revokes it by its `jti`. Bob may not mint.
#[tokio::test]
async fn alice_mints_a_read_only_key_for_a_script_and_revokes_it() {
    let Some(issuer) = issuer() else { return };
    let svc = Service::boot(&issuer).await;
    let (alice, bob) = (alice(&issuer).await, bob(&issuer).await);
    let (code, _) = svc
        .patch_profile(As::Bearer(&alice), json!({ "display_name": "Alice" }))
        .await;
    assert_eq!(code, StatusCode::OK);
    let (code, report) = svc
        .file(As::Bearer(&alice), "finance", "Q3 travel costs")
        .await;
    assert_eq!(code, StatusCode::CREATED, "{report}");
    let report = format!("/api/reports/{}", report["id"].as_str().unwrap());

    let (code, minted) = svc
        .post(
            As::Bearer(&alice),
            "/j/keys",
            json!({ "actions": ["read-report"], "expires_in": "1h" }),
        )
        .await;
    assert_eq!(code, StatusCode::CREATED, "{minted}");
    let key = minted["key"].as_str().unwrap().to_string();
    let (code, _) = svc
        .post(As::Bearer(&bob), "/j/keys", json!({ "expires_in": "1h" }))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // The key alone: no token, and Keycloak is not asked. It carries a snapshot of
    // Alice as she was resolved when she minted it, `office` from userinfo included,
    // which `userinfo` is never asked again for.
    let (code, read) = svc.get(As::ApiKey(&key), &report).await;
    assert_eq!(code, StatusCode::OK, "{read}");
    assert_eq!(read["title"], "Q3 travel costs");
    let (_, me) = svc.get(As::ApiKey(&key), "/api/me").await;
    assert_eq!(me["credential"], "signed_key");
    assert_eq!(me["actions"], json!(["read-report"]));
    assert_eq!(me["attributes"]["department"], "finance");
    assert_eq!(me["attributes"]["office"], "Berlin");

    // Held to `read-report`: Alice may list and file, her key may not.
    assert_eq!(
        svc.get(As::ApiKey(&key), "/api/departments/finance/reports")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.file(As::ApiKey(&key), "finance", "From a script")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // A signed key never mints another.
    let (code, _) = svc
        .post(As::ApiKey(&key), "/j/keys", json!({ "expires_in": "1h" }))
        .await;
    assert_eq!(code, StatusCode::FORBIDDEN);

    // Other services verify these keys with the published public key.
    let (code, jwks) = svc.get(As::Nobody, "/j/jwks.json").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(jwks["keys"][0]["kid"], "example-1");
    assert!(jwks["keys"][0].get("d").is_none(), "{jwks}");

    // Revoked by its `jti`: refused at once by this replica, which notes it in its own
    // list; other replicas would from their list's next refresh on.
    let (code, body) = svc
        .send(
            As::Bearer(&alice),
            Method::DELETE,
            &format!("/j/keys/{}", minted["id"].as_str().unwrap()),
            Some(json!({ "expires_at": minted["expires_at"], "reason": "the script is retired" })),
        )
        .await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        svc.get(As::ApiKey(&key), &report).await.0,
        StatusCode::UNAUTHORIZED
    );
    svc.stop().await;
}
