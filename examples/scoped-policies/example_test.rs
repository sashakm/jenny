//! End-to-end tests: each boots the real service through [`build`](crate::build), on
//! port `0`, with a copy of `policies/` of its own, and drives it over HTTP with keys
//! minted as `scoped-policies keys mint` mints them. No backend: scopes, memberships,
//! links and issues are all in memory.
//!
//! Every scope, membership and link is made through `/j/scopes` by someone the policies
//! let, starting from the bootstrap admin's key: nothing is seeded behind the service's
//! back.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jenny::security::CedarAuthorizer;
use jenny::server::keys::{Command, KeysCommand, MintArgs};
use jenny::server::{ConfigSource, JennyServer, ServerArgs};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

/// A running service, the files it reads, and its policies' authorizer.
struct Service {
    client: Client,
    base: String,
    args: ServerArgs,
    /// This test's own directory: the configuration and the policies, removed at `stop`.
    dir: PathBuf,
    policies_dir: PathBuf,
    policies: Arc<CedarAuthorizer>,
    handle: jenny::server::ServerHandle,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Service {
    /// Boot it, with `policies/` copied into a directory of this test's own and reloaded
    /// every second, and stored scopes re-read every second.
    async fn boot() -> Self {
        let dir = std::env::temp_dir().join(format!("scoped-policies-{}", Uuid::new_v4()));
        let policies_dir = dir.join("policies");
        std::fs::create_dir_all(&policies_dir).unwrap();
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/scoped-policies/policies");
        for entry in std::fs::read_dir(&source).unwrap() {
            let path = entry.unwrap().path();
            std::fs::copy(&path, policies_dir.join(path.file_name().unwrap())).unwrap();
        }
        let config = dir.join("config.yaml");
        std::fs::write(
            &config,
            format!(
                "service_name: scoped-policies\n\
                 security:\n\
                 \x20 signed_keys:\n\
                 \x20   keys:\n\
                 \x20     - kid: example-1\n\
                 \x20       path: {manifest}/../../docs/data/test-keys/ed25519.pem\n\
                 \x20 policies:\n\
                 \x20   files: [{policies}/]\n\
                 \x20   schema: {policies}/schema.cedarschema\n\
                 \x20   reload: {{ interval: 1s }}\n\
                 \x20 scopes:\n\
                 \x20   refresh_interval: 1s\n\
                 \x20   max_staleness: 30s\n",
                manifest = env!("CARGO_MANIFEST_DIR"),
                policies = policies_dir.display(),
            ),
        )
        .unwrap();
        let args = ServerArgs {
            address: Some("127.0.0.1:0".to_string()),
            config_path: Some(config.display().to_string()),
            // Nothing from a `JENNY__…` variable the backend recipes set.
            env_prefix: Some("SCOPED_POLICIES_EXAMPLE".to_string()),
            ..Default::default()
        };
        // `from_config` rather than `from_parsed_args`, which installs the process's
        // telemetry: the tests beside this one boot services too.
        let source = ConfigSource::load(&args).unwrap();
        let config = source.server_config(&args).unwrap();
        let server = JennyServer::from_config(config, source, jenny::service!()).unwrap();
        let policies = server.policies().unwrap().clone();
        let parts = crate::build(server).unwrap().bind().await.unwrap();
        let base = format!("http://{}", parts.local_addr().unwrap());
        let handle = parts.handle();
        let serving = tokio::spawn(parts.serve());
        Self {
            client: Client::new(),
            base,
            args,
            dir,
            policies_dir,
            policies,
            handle,
            serving,
        }
    }

    async fn stop(self) {
        self.handle.shutdown();
        self.serving.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// A key for `owner`, as `scoped-policies keys mint --owner <owner> --scope … --attr
    /// 'roles=[…]'` mints it, offline.
    fn key(&self, owner: &str, roles: &[&str], scopes: &[&str]) -> String {
        let mint = Command::Keys(KeysCommand::Mint(MintArgs {
            owner: owner.into(),
            scopes: scopes.iter().map(ToString::to_string).collect(),
            actions: vec![],
            expires: Duration::from_secs(3600),
            attributes: if roles.is_empty() {
                vec![]
            } else {
                vec![("roles".into(), json!(roles))]
            },
        }));
        jenny::server::keys::run(&mint, &self.args, &jenny::service!()).unwrap()
    }

    async fn send(
        &self,
        key: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .header("authorization", format!("ApiKey {key}"));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, key: &str, path: &str) -> StatusCode {
        self.send(key, Method::GET, path, None).await.0
    }

    async fn post(&self, key: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(key, Method::POST, path, Some(body)).await
    }

    async fn put(&self, key: &str, path: &str, body: Value) -> StatusCode {
        self.send(key, Method::PUT, path, Some(body)).await.0
    }

    async fn delete(&self, key: &str, path: &str) -> StatusCode {
        self.send(key, Method::DELETE, path, None).await.0
    }

    /// Create a scope; asserts it was.
    async fn scope(&self, key: &str, id: &str, parents: &[&str]) {
        let (status, body) = self
            .post(key, "/j/scopes", json!({ "id": id, "parents": parents }))
            .await;
        assert_eq!(status, StatusCode::CREATED, "creating {id}: {body}");
    }

    /// Add `user` to `scope`; asserts it was.
    async fn member(&self, key: &str, scope: &str, user: &str) {
        let status = self
            .send(
                key,
                Method::PUT,
                &format!("/j/scopes/{scope}/members/{user}"),
                None,
            )
            .await
            .0;
        assert_eq!(status, StatusCode::NO_CONTENT, "adding {user} to {scope}");
    }

    /// Link `template` in `scope`, on `resource`, for `user`: the status and the link.
    async fn link(
        &self,
        key: &str,
        scope: &str,
        template: &str,
        resource: &str,
        user: &str,
    ) -> (StatusCode, Value) {
        self.post(
            key,
            &format!("/j/scopes/{scope}/links"),
            json!({
                "template": template,
                "resource": resource,
                "principal": { "kind": "user", "id": user },
            }),
        )
        .await
    }

    /// File an issue in `project`: the status, and its id when it was filed.
    async fn file(&self, key: &str, project: &str, title: &str) -> (StatusCode, String) {
        let (status, body) = self
            .post(
                key,
                &format!("/api/projects/{project}/issues"),
                json!({ "title": title }),
            )
            .await;
        (status, body["id"].as_str().unwrap_or_default().to_string())
    }

    /// Close an issue: the status.
    async fn close(&self, key: &str, id: &str) -> StatusCode {
        self.put(
            key,
            &format!("/api/issues/{id}"),
            json!({ "title": "Closed", "status": "closed" }),
        )
        .await
    }

    /// Rewrite a policy file in the directory the service reloads from.
    /// Rewrite a policy file in the directory the service reloads from, whole: written
    /// beside it under a name the source ignores, then renamed over it, so that a reload
    /// never reads it half-written (or truncated, which would be a valid, empty file).
    fn write_policy(&self, name: &str, text: &str) {
        let staged = self.policies_dir.join(format!("{name}.staged"));
        std::fs::write(&staged, text).unwrap();
        std::fs::rename(&staged, self.policies_dir.join(name)).unwrap();
    }

    /// Wait until the policy set in force differs from `before`: the next reload that
    /// applied something, within a second or so.
    async fn reloaded(&self, before: &Option<String>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while &self.policies.digest() == before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the policies were not reloaded"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// The keys of the people in these tests.
struct People {
    /// The bootstrap admin: `Admin`, from the operator.
    root: String,
    /// Acme's tenant admin, by a `tenant-admin` link.
    ada: String,
    /// The platform team's lead, by a `team-lead` link: a member, not an engineer.
    lee: String,
    /// An engineer in the platform team.
    eve: String,
    /// Support, a member of `acme.platform.web` only, not an engineer.
    sam: String,
    /// An engineer in the mobile team's `acme.mobile.labs`.
    kim: String,
    /// An engineer at Globex.
    gus: String,
    /// Nobody's member.
    olga: String,
}

/// Acme and Globex, set up as their admins would through `/j/scopes`:
///
/// ```text
/// acme                         ada (tenant admin)
/// ├── acme.platform            lee (lead), eve (engineer)
/// │   ├── acme.platform.api
/// │   ├── acme.platform.web    sam
/// │   └── acme.platform.legacy (archived in ceiling.cedar)
/// └── acme.mobile
///     └── acme.mobile.labs     kim (engineer)
/// globex
/// └── globex.core              gus (engineer)
///     └── globex.core.billing
/// ```
async fn org(svc: &Service) -> People {
    let people = People {
        root: svc.key("root", &["Admin"], &[]),
        ada: svc.key("ada", &[], &[]),
        lee: svc.key("lee", &[], &[]),
        eve: svc.key("eve", &["Engineer"], &[]),
        sam: svc.key("sam", &[], &[]),
        kim: svc.key("kim", &["Engineer"], &[]),
        gus: svc.key("gus", &["Engineer"], &[]),
        olga: svc.key("olga", &[], &[]),
    };
    let (root, ada) = (&people.root, &people.ada);

    // The bootstrap admin makes the tenants, and Acme's first admin.
    svc.scope(root, "acme", &[]).await;
    svc.scope(root, "globex", &[]).await;
    svc.member(root, "acme", "ada").await;
    let (status, body) = svc.link(root, "acme", "tenant-admin", "acme", "ada").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Ada builds Acme.
    svc.scope(ada, "acme.platform", &["acme"]).await;
    for project in [
        "acme.platform.api",
        "acme.platform.web",
        "acme.platform.legacy",
    ] {
        svc.scope(ada, project, &["acme.platform"]).await;
    }
    svc.scope(ada, "acme.mobile", &["acme"]).await;
    svc.scope(ada, "acme.mobile.labs", &["acme.mobile"]).await;
    svc.member(ada, "acme.platform", "lee").await;
    svc.member(ada, "acme.platform", "eve").await;
    svc.member(ada, "acme.platform.web", "sam").await;
    svc.member(ada, "acme.mobile.labs", "kim").await;
    let (status, body) = svc
        .link(ada, "acme", "team-lead", "acme.platform", "lee")
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // A tenant admin has no say in another tenant, nor can make one.
    assert_eq!(
        svc.post(
            ada,
            "/j/scopes",
            json!({ "id": "globex.core", "parents": ["globex"] })
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.post(ada, "/j/scopes", json!({ "id": "initech" }))
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // The bootstrap admin builds Globex.
    svc.scope(root, "globex.core", &["globex"]).await;
    svc.scope(root, "globex.core.billing", &["globex.core"])
        .await;
    svc.member(root, "globex.core", "gus").await;
    people
}

/// Members read their tenant's issues, engineers write their team's, a non-member of
/// Acme gets nothing in it, and a member removed loses access at once.
#[tokio::test]
async fn members_read_engineers_write_and_outsiders_get_nothing() {
    let svc = Service::boot().await;
    let p = org(&svc).await;

    let (status, api) = svc.file(&p.eve, "acme.platform.api", "Timeouts").await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, web) = svc.file(&p.eve, "acme.platform.web", "Login fails").await;
    assert_eq!(status, StatusCode::CREATED);

    // Everyone in Acme reads, from the project, the team, another team, the tenant.
    for (who, key) in [
        ("eve", &p.eve),
        ("sam", &p.sam),
        ("kim", &p.kim),
        ("ada", &p.ada),
    ] {
        assert_eq!(
            svc.get(key, &format!("/api/issues/{api}")).await,
            StatusCode::OK,
            "{who}"
        );
        assert_eq!(
            svc.get(key, "/api/projects/acme.platform.web/issues").await,
            StatusCode::OK,
            "{who}"
        );
    }
    let (_, listed) = svc
        .send(
            &p.sam,
            Method::GET,
            "/api/projects/acme.platform.web/issues",
            None,
        )
        .await;
    assert_eq!(listed["items"][0]["id"], json!(web));

    // Only the platform team's engineers write there: not Sam (no role), not Kim (another team).
    assert_eq!(svc.close(&p.eve, &web).await, StatusCode::OK);
    assert_eq!(svc.close(&p.sam, &web).await, StatusCode::FORBIDDEN);
    assert_eq!(svc.close(&p.kim, &web).await, StatusCode::FORBIDDEN);
    assert_eq!(
        svc.file(&p.sam, "acme.platform.web", "x").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.file(&p.kim, "acme.platform.api", "x").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.file(&p.kim, "acme.mobile.labs", "x").await.0,
        StatusCode::CREATED
    );

    // Gus, an engineer at Globex, and Olga, nobody's member, get nothing in Acme: not an
    // issue, not a listing, not a write, not a scope. A project that does not exist
    // looks the same to them.
    for (who, key) in [("gus", &p.gus), ("olga", &p.olga)] {
        assert_eq!(
            svc.get(key, &format!("/api/issues/{api}")).await,
            StatusCode::FORBIDDEN,
            "{who}"
        );
        for project in ["acme.platform.api", "acme.nowhere"] {
            assert_eq!(
                svc.get(key, &format!("/api/projects/{project}/issues"))
                    .await,
                StatusCode::FORBIDDEN,
                "{who}"
            );
            assert_eq!(
                svc.file(key, project, "x").await.0,
                StatusCode::FORBIDDEN,
                "{who}"
            );
        }
        assert_eq!(svc.close(key, &api).await, StatusCode::FORBIDDEN, "{who}");
        assert_eq!(
            svc.delete(key, &format!("/api/issues/{api}")).await,
            StatusCode::FORBIDDEN,
            "{who}"
        );
        assert_eq!(
            svc.get(key, "/j/scopes/acme").await,
            StatusCode::FORBIDDEN,
            "{who}"
        );
    }
    // Issues are filed in projects only, whoever asks: not in a team, where `teams` would
    // be the tenant and any engineer in Acme could write, nor under an upper-case id.
    for project in ["acme.platform", "acme"] {
        assert_eq!(
            svc.file(&p.root, project, "x").await.0,
            StatusCode::BAD_REQUEST,
            "{project}"
        );
    }
    assert_eq!(
        svc.file(&p.eve, "ACME.platform.api", "x").await.0,
        StatusCode::BAD_REQUEST
    );
    // Gus writes at Globex, where he is a member.
    assert_eq!(
        svc.file(&p.gus, "globex.core.billing", "Rounding").await.0,
        StatusCode::CREATED
    );
    // Only the bootstrap admin learns that a project does not exist.
    assert_eq!(
        svc.get(&p.root, "/api/projects/acme.nowhere/issues").await,
        StatusCode::NOT_FOUND
    );

    // Eve leaves the team: from the next request on, she reads and writes nothing.
    assert_eq!(
        svc.delete(&p.ada, "/j/scopes/acme.platform/members/eve")
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        svc.get(&p.eve, &format!("/api/issues/{api}")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(svc.close(&p.eve, &api).await, StatusCode::FORBIDDEN);

    svc.stop().await;
}

/// A team lead links `contributor` for one user on one project: he writes there and
/// nowhere else, a link outside the lead's team is refused, and unlinking takes the
/// right away.
#[tokio::test]
async fn a_team_lead_delegates_writing_one_project() {
    let svc = Service::boot().await;
    let p = org(&svc).await;
    let (_, web) = svc.file(&p.eve, "acme.platform.web", "Login fails").await;
    let (_, api) = svc.file(&p.eve, "acme.platform.api", "Timeouts").await;
    assert_eq!(svc.close(&p.sam, &web).await, StatusCode::FORBIDDEN);

    // What Lee may link, with the templates' descriptions and text: no other policy.
    let (status, offered) = svc
        .send(&p.lee, Method::GET, "/j/scopes/acme.platform/links", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let templates: Vec<&str> = offered["templates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert!(templates.contains(&"contributor"), "{offered}");
    assert!(
        !offered.to_string().contains("archived"),
        "a forbid leaked: {offered}"
    );

    let (status, link) = svc
        .link(
            &p.lee,
            "acme.platform",
            "contributor",
            "acme.platform.web",
            "sam",
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{link}");
    let link = link["id"].as_str().unwrap().to_string();

    // Sam now writes in web, and only there.
    assert_eq!(svc.close(&p.sam, &web).await, StatusCode::OK);
    assert_eq!(
        svc.file(&p.sam, "acme.platform.web", "Also Firefox")
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(svc.close(&p.sam, &api).await, StatusCode::FORBIDDEN);
    assert_eq!(
        svc.file(&p.sam, "acme.platform.api", "x").await.0,
        StatusCode::FORBIDDEN
    );

    // Outside Lee's team: a link in another scope is not his to make (403), and a link in
    // his team on a project outside it is refused (400). Nor may he link for Olga, who is
    // no member of the team.
    let (status, _) = svc
        .link(
            &p.lee,
            "acme.mobile",
            "contributor",
            "acme.mobile.labs",
            "sam",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = svc
        .link(
            &p.lee,
            "acme.platform",
            "contributor",
            "acme.mobile.labs",
            "sam",
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = svc
        .link(
            &p.lee,
            "acme.platform",
            "contributor",
            "acme.platform.web",
            "olga",
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Nor link what is not delegable: the ceiling is a policy, not a template.
    let (status, _) = svc
        .link(
            &p.lee,
            "acme.platform",
            "archived",
            "acme.platform.web",
            "sam",
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // But any delegable template, for any member, himself too (delegable.cedar): Lee
    // makes himself `tenant-admin` of his team, and manages its members. Never more than
    // the team, and no tenant admin moves a scope out of its tenant.
    let (status, own) = svc
        .link(
            &p.lee,
            "acme.platform",
            "tenant-admin",
            "acme.platform",
            "lee",
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{own}");
    svc.member(&p.lee, "acme.platform.api", "sam").await;
    assert_eq!(
        svc.put(&p.lee, "/j/scopes/acme.mobile/members/sam", json!(null))
            .await,
        StatusCode::FORBIDDEN
    );
    for key in [&p.lee, &p.ada] {
        assert_eq!(
            svc.put(key, "/j/scopes/acme.platform/parents", json!([]))
                .await,
            StatusCode::FORBIDDEN
        );
    }

    // Unlinked, Sam reads again and writes nothing.
    assert_eq!(
        svc.delete(&p.lee, &format!("/j/scopes/acme.platform/links/{link}"))
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(svc.close(&p.sam, &web).await, StatusCode::FORBIDDEN);
    assert_eq!(
        svc.get(&p.sam, &format!("/api/issues/{web}")).await,
        StatusCode::OK
    );

    svc.stop().await;
}

/// The archived project's forbid is a ceiling: no permit (the engineers', the admin's)
/// and no link gets a delete past it, though writing there still works.
#[tokio::test]
async fn the_ceiling_holds_against_every_permit_and_link() {
    let svc = Service::boot().await;
    let p = org(&svc).await;
    let (status, legacy) = svc.file(&p.eve, "acme.platform.legacy", "Old bug").await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, api) = svc.file(&p.eve, "acme.platform.api", "Timeouts").await;

    let (status, _) = svc
        .link(
            &p.lee,
            "acme.platform",
            "contributor",
            "acme.platform.legacy",
            "eve",
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    for (who, key) in [("eve: permit and link", &p.eve), ("root: Admin", &p.root)] {
        assert_eq!(
            svc.delete(key, &format!("/api/issues/{legacy}")).await,
            StatusCode::FORBIDDEN,
            "{who}"
        );
    }
    // Only deletes are ruled out, and only there.
    assert_eq!(svc.close(&p.eve, &legacy).await, StatusCode::OK);
    assert_eq!(
        svc.delete(&p.eve, &format!("/api/issues/{api}")).await,
        StatusCode::NO_CONTENT
    );

    svc.stop().await;
}

/// A key scoped to one project reads it, and is denied its sibling, though its owner
/// reads both (ADR-023).
#[tokio::test]
async fn a_key_scoped_to_a_project_reads_it_and_not_its_sibling() {
    let svc = Service::boot().await;
    let p = org(&svc).await;
    let (_, api) = svc.file(&p.eve, "acme.platform.api", "Timeouts").await;
    let (_, web) = svc.file(&p.eve, "acme.platform.web", "Login fails").await;
    let scoped = svc.key("eve", &["Engineer"], &["acme.platform.api"]);

    for issue in [&api, &web] {
        assert_eq!(
            svc.get(&p.eve, &format!("/api/issues/{issue}")).await,
            StatusCode::OK
        );
    }
    assert_eq!(
        svc.get(&scoped, &format!("/api/issues/{api}")).await,
        StatusCode::OK
    );
    assert_eq!(
        svc.get(&scoped, "/api/projects/acme.platform.api/issues")
            .await,
        StatusCode::OK
    );
    assert_eq!(svc.close(&scoped, &api).await, StatusCode::OK);
    assert_eq!(
        svc.get(&scoped, &format!("/api/issues/{web}")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.get(&scoped, "/api/projects/acme.platform.web/issues")
            .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.file(&scoped, "acme.platform.web", "x").await.0,
        StatusCode::FORBIDDEN
    );
    // Nor does it reach the scopes above its project.
    assert_eq!(
        svc.get(&scoped, "/j/scopes/acme.platform").await,
        StatusCode::FORBIDDEN
    );

    svc.stop().await;
}

/// A policy file changed while the service runs is in force after the reload interval,
/// with no restart; a set that does not validate is not applied, and the last good one
/// keeps answering.
#[tokio::test]
async fn policies_change_at_runtime_and_a_broken_set_is_not_applied() {
    let svc = Service::boot().await;
    let p = org(&svc).await;
    let mut web = Vec::new();
    for title in ["One", "Two", "Three"] {
        web.push(svc.file(&p.eve, "acme.platform.web", title).await.1);
    }
    assert_eq!(
        svc.delete(&p.eve, &format!("/api/issues/{}", web[0])).await,
        StatusCode::NO_CONTENT
    );

    // Archive `acme.platform.web` too.
    let archived = include_str!("policies/ceiling.cedar");
    let both = archived.replace(
        "resource in Scope::\"acme.platform.legacy\"\n);",
        "resource in Scope::\"acme.platform.legacy\"\n);\n\n@id(\"archived-web\")\n\
         forbid (principal, action == Action::\"delete-issue\", resource in Scope::\"acme.platform.web\");",
    );
    assert_ne!(
        both, archived,
        "ceiling.cedar no longer reads as this test expects"
    );
    let before = svc.policies.digest();
    svc.write_policy("ceiling.cedar", &both);
    svc.reloaded(&before).await;
    assert_eq!(
        svc.delete(&p.eve, &format!("/api/issues/{}", web[1])).await,
        StatusCode::FORBIDDEN
    );

    // A set that does not validate: an action the schema does not declare. Written
    // first, then the ceiling without web's forbid, which would allow deletes again if
    // the set loaded. It does not, and the last good set keeps answering.
    let in_force = svc.policies.digest();
    svc.write_policy(
        "broken.cedar",
        "@id(\"broken\")\npermit (principal, action == Action::\"fly\", resource);\n",
    );
    svc.write_policy("ceiling.cedar", archived);
    let refused = svc.policies.refresh().await;
    assert!(refused.is_err(), "a set naming an undeclared action loaded");
    assert_eq!(svc.policies.digest(), in_force);
    assert_eq!(
        svc.delete(&p.eve, &format!("/api/issues/{}", web[1])).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.get(&p.sam, &format!("/api/issues/{}", web[1])).await,
        StatusCode::OK
    );

    // Fixed, it loads at the next look: web is no longer archived.
    std::fs::remove_file(svc.policies_dir.join("broken.cedar")).unwrap();
    svc.reloaded(&in_force).await;
    assert_eq!(
        svc.delete(&p.eve, &format!("/api/issues/{}", web[1])).await,
        StatusCode::NO_CONTENT
    );

    svc.stop().await;
}

/// Merging a project into another is refused while a link or a policy names it; once
/// unlinked it succeeds, and the merged project's members are the target's.
#[tokio::test]
async fn a_merge_waits_until_nothing_names_the_scope() {
    let svc = Service::boot().await;
    let p = org(&svc).await;
    let (_, api) = svc.file(&p.eve, "acme.platform.api", "Timeouts").await;
    // Kim, of mobile's labs, reads platform's issues as everyone in Acme does, and may
    // not write them.
    assert_eq!(svc.close(&p.kim, &api).await, StatusCode::FORBIDDEN);

    let (status, link) = svc
        .link(&p.ada, "acme", "contributor", "acme.mobile.labs", "kim")
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let link = link["id"].as_str().unwrap().to_string();

    let into = json!({ "into": "acme.platform.api" });
    let (labs, legacy) = (
        "/j/scopes/acme.mobile.labs/merge",
        "/j/scopes/acme.platform.legacy/merge",
    );
    // A link names labs.
    let (status, refused) = svc.post(&p.ada, labs, into.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    // ceiling.cedar names legacy.
    let (status, refused) = svc.post(&p.ada, legacy, into.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    assert_eq!(
        svc.delete(&p.ada, &format!("/j/scopes/acme/links/{link}"))
            .await,
        StatusCode::NO_CONTENT
    );
    let (status, merged) = svc.post(&p.ada, labs, into).await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_eq!(
        merged["moved_members"].as_array().map(Vec::len),
        Some(1),
        "{merged}"
    );
    // Gone, and so no longer in Acme: Ada's `tenant-admin` link does not reach it, and
    // only the bootstrap admin learns it does not exist.
    assert_eq!(
        svc.get(&p.ada, "/j/scopes/acme.mobile.labs").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        svc.get(&p.root, "/j/scopes/acme.mobile.labs").await,
        StatusCode::NOT_FOUND
    );

    // Kim is a member of api now, in the platform team: an engineer there, who writes
    // its issues (she read them before, as everyone in Acme does).
    assert_eq!(svc.close(&p.kim, &api).await, StatusCode::OK);
    assert_eq!(
        svc.file(&p.kim, "acme.platform.api", "Moved over").await.0,
        StatusCode::CREATED
    );

    svc.stop().await;
}
