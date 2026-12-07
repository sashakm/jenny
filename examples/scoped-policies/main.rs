//! A multi-tenant project tracker, and a guide to scoped Cedar policies (ADR-025): how
//! to model tenants and nested scopes, put resources into them, grant through
//! memberships and delegated templates, hold API keys to a scope, change policies at
//! runtime, and merge scopes.
//!
//! ```text
//! domain/            issues, filed in a project (a scope id)
//! application/       the use cases, each asking Cedar about the issue inside its project
//! adapter/inbound    HTTP in
//! policies/          schema.cedarschema, access.cedar, ceiling.cedar, delegable.cedar
//! main.rs            the composition root
//! ```
//!
//! ## 1. The model
//!
//! A **scope** is a Cedar entity, `Scope::"<id>"`, whose parents are the scopes it is
//! nested in. A scope without parents is a **tenant**; there is no other tenant concept.
//! Here a tenant holds teams, and a team holds projects:
//!
//! ```text
//! acme                          globex
//! └── acme.platform             └── globex.core
//!     ├── acme.platform.api         └── globex.core.billing
//!     ├── acme.platform.web
//!     └── acme.platform.legacy  (archived: see ceiling.cedar)
//! ```
//!
//! A **membership** makes a principal a member of scopes. jenny stores scopes and
//! memberships (`Scope` and `Membership` aggregates behind the `Scopes` port), and adds
//! them to every Cedar request: the principal's memberships become its parents, and each
//! scope gets its stored parents. Cedar's `in` is transitive, so:
//!
//! - `resource in Scope::"acme"` holds for a resource in any project under `acme`;
//! - `principal in Scope::"acme"` holds for a member of `acme`, **and for a member of
//!   any scope nested in it**. Membership flows up: a member of `acme.platform.web` is a
//!   member of `acme.platform` and of `acme` as far as any policy can tell.
//!
//! So a policy grants within a scope to the members of a scope it names, and "a member
//! of a team" includes the members of the team's projects. Policies that need finer
//! lines than that draw them with roles, or with links (section 4).
//!
//! ## 2. The schema
//!
//! `policies/schema.cedarschema` is validated in strict mode. Three kinds of line exist
//! only because of scopes, and jenny refuses a schema without the first two once stored
//! scopes are attached:
//!
//! ```cedarschema
//! entity Scope in [Scope];                    // scopes nest
//! entity User in [Role, Scope];               // members are `in` their scopes
//! entity Issue in [Scope] { teams: Set<Scope>, tenants: Set<Scope> };  // resources sit in one
//! ```
//!
//! and the actions the `scopes` endpoint group asks about `Scope`: `create-scope`,
//! `read-scope`, `update-scope`, `delete-scope`, `add-member`, `remove-member`,
//! `merge-scope`, `link-policy`, `unlink-policy` and `read-policy-links`.
//!
//! ## 3. Where resources get their parents
//!
//! Cedar knows only what a request tells it. An issue is in a project because the use
//! case that asks about it says so, in [`application::issues::resource`]:
//!
//! ```ignore
//! Resource::new(kind, id)
//!     .within(Resource::new(SCOPE_KIND, project))   // <- the line
//! ```
//!
//! Forget it and the issue is in no scope: no member's permit reaches it, no scoped key
//! covers it, and no `forbid … resource in Scope::…` guards it. For an existing issue
//! the project is the stored one, never one the request names; filing and listing ask
//! about the project the path names. jenny adds the scopes above it. Issues are filed
//! in projects only (a scope under a team, with a lower-case id), so `teams` is always
//! a team.
//!
//! The same function gives the issue two attributes, `teams` and `tenants`, read from
//! the stored scopes on every request. A policy cannot say "the caller is a member of
//! some scope above this issue": `in` needs a scope to test against. These give it one
//! without naming a tenant, so a tenant created at runtime needs no policy edit.
//!
//! **No route gate.** jenny-rest's `Authorization` layer asks about the route template,
//! which is in no project, and a key scoped to a project is held to its scope on every
//! question, so the gate would refuse it everything. The use cases ask about the issue
//! instead (see `adapter/inbound/rest.rs`).
//!
//! ## 4. Writing policies
//!
//! A **permit** grants; `access.cedar` has three. Everyone in a tenant reads its issues
//! (by section 1, that is what "a member of the project or of any scope above it"
//! amounts to); engineers write their team's; the bootstrap admin does anything:
//!
//! ```cedar
//! permit (principal, action in [Action::"read-issue", Action::"list-issues"], resource)
//! when { principal in resource.tenants };
//!
//! permit (principal in Role::"Engineer", action in [Action::"write-issue", Action::"delete-issue"], resource)
//! when { principal in resource.teams };
//! ```
//!
//! A **ceiling** is a `forbid`. In Cedar a forbid overrides every permit, so nothing a
//! policy or a link grants gets past it. `ceiling.cedar` archives a project: no one
//! deletes its issues, not even an `Admin`.
//!
//! ```cedar
//! forbid (principal, action == Action::"delete-issue", resource in Scope::"acme.platform.legacy");
//! ```
//!
//! A **template** has slots, and grants nothing until it is linked. `@delegable` lets a
//! delegate link it, filling `?principal` (a user, or a scope: its members) and
//! `?resource` (the scope the link is made in, or one nested in it). Only a `permit`
//! whose head says `resource in ?resource` may be delegable; anything else stops the
//! policies from loading. `delegable.cedar` has `contributor` (write one project's
//! issues, without the `Engineer` role), `team-lead` (link within a team) and
//! `tenant-admin` (run a tenant):
//!
//! ```cedar
//! @id("contributor")
//! @delegable
//! @description("Read, file, edit and delete the issues of a project")
//! permit (principal in ?principal, action in [ … ], resource in ?resource);
//! ```
//!
//! A link's `?principal` must be a member of the scope it is linked in (or of a scope
//! nested in it), unless that scope was created with `"open_grants": true`. A link
//! whose principal stops being a member stops applying.
//!
//! Linking is authorized on the scope, not the template: whoever may link in a scope
//! may link every `@delegable` template there, for any member, themselves included. A
//! team lead can make himself `tenant-admin` of his team. Make delegable only what
//! every delegate may grant (`delegable.cedar` says what that means here).
//!
//! **The bootstrap admin** is whoever holds `Role::"Admin"`, which only a key minted by
//! the operator carries (`keys mint --attr 'roles=["Admin"]'`, below): the operator
//! holds the signing key, so that is configuration, not data. Everything else
//! (tenants, teams, projects, members, links) is made through the endpoints, by people
//! the policies let.
//!
//! ## 5. The endpoints
//!
//! jenny-server serves the `scopes` endpoint group under `/j/scopes` once
//! `with_scopes`, `with_policy_links` and `with_authenticator` are called (`build`
//! below). Each route is a use case that asks Cedar about `Scope::"<id>"`:
//!
//! | Route | Asks |
//! |---|---|
//! | `POST /j/scopes` `{"id", "parents", "name", "open_grants"}` | `create-scope` on each parent (on the scope, for a tenant) |
//! | `GET /j/scopes/{id}`, `DELETE /j/scopes/{id}` | `read-scope`, `delete-scope` |
//! | `PUT /j/scopes/{id}/parents` `["…"]` | `update-scope` on it and on each parent added or removed |
//! | `PUT`/`DELETE /j/scopes/{id}/members/{user}` | `add-member`/`remove-member` |
//! | `GET`/`POST /j/scopes/{id}/links`, `DELETE …/links/{link}` | `read-policy-links`/`link-policy`/`unlink-policy` |
//! | `POST /j/scopes/{id}/merge` `{"into"}` | `merge-scope` on both |
//!
//! Every write applies in this replica at once, and in the others within
//! `security.scopes.refresh_interval`. Policy files reload on their own, every
//! `security.policies.reload.interval`; a set that does not load is logged, and the
//! last good one keeps answering.
//!
//! **Merging** `A` into `B` moves `A`'s members and child scopes to `B` and removes
//! `A`. It is refused (`409`) while a link or a policy names `A`, or while a `forbid`
//! guards an ancestor of `A` that `B` is not under, and it never rewrites
//! one: pointing a grant on `A` at `B` could give `A`'s grantees `B`'s issues, which
//! nobody decided. So an admin unlinks and edits first, then merges. Issues filed in `A`
//! still name `A`; migrating them, for example on the `scope.merged` event, is the
//! service's job (ADR-025). This example does not: until then they are in a scope that
//! no longer exists, under no team or tenant, and only the bootstrap admin reaches them.
//!
//! ## 6. When the store is unreachable: `max_staleness`
//!
//! Each replica holds every scope, membership and link in memory, re-read every
//! `refresh_interval` (10 s). If none of those reads has succeeded for `max_staleness`
//! (5 min), no request is allowed: every Cedar question is answered "unavailable", a
//! 503 with `Retry-After`, and readiness fails, until a read succeeds. It fails closed
//! because dropping scopes would also stop every `forbid … resource in Scope::…` from
//! matching; it is a 503 rather than a 403 because the policies have not said no. The
//! same holds before the first read.
//!
//! ## 7. Run it
//!
//! ```sh
//! cargo run --example scoped-policies --features server,security -- \
//!   --config-path examples/scoped-policies/config.yaml
//! ```
//!
//! In another shell, mint keys with the service's own binary, which reads the signing
//! key from the configuration:
//!
//! ```sh
//! mint() { cargo run -q --example scoped-policies --features server,security -- \
//!   --config-path examples/scoped-policies/config.yaml keys mint --expires 1h --owner "$@"; }
//! ROOT=$(mint root --attr 'roles=["Admin"]')
//! ADA=$(mint ada)
//! EVE=$(mint eve --attr 'roles=["Engineer"]')
//! SAM=$(mint sam)
//! S=localhost:8000/j/scopes; JSON='content-type: application/json'
//!
//! # The bootstrap admin creates a tenant, adds a member, and links tenant-admin for her.
//! curl -X POST $S -H "authorization: ApiKey $ROOT" -H "$JSON" -d '{"id": "acme", "name": "Acme"}'  # 201
//! curl -X PUT $S/acme/members/ada -H "authorization: ApiKey $ROOT"                                  # 204
//! curl -X POST $S/acme/links -H "authorization: ApiKey $ROOT" -H "$JSON" \
//!   -d '{"template": "tenant-admin", "principal": {"kind": "user", "id": "ada"}}'                   # 201
//!
//! # Ada builds her tenant: a team, a project, members.
//! curl -X POST $S -H "authorization: ApiKey $ADA" -H "$JSON" -d '{"id": "acme.platform", "parents": ["acme"]}'
//! curl -X POST $S -H "authorization: ApiKey $ADA" -H "$JSON" -d '{"id": "acme.platform.web", "parents": ["acme.platform"]}'
//! curl -X PUT $S/acme.platform/members/eve -H "authorization: ApiKey $ADA"                           # 204
//! curl -X PUT $S/acme.platform.web/members/sam -H "authorization: ApiKey $ADA"                       # 204
//!
//! # Eve, an engineer in the team, files an issue; Sam reads it, and may not file one.
//! I=localhost:8000/api/projects/acme.platform.web/issues
//! curl -X POST $I -H "authorization: ApiKey $EVE" -H "$JSON" -d '{"title": "Login fails on Safari"}'  # 201
//! curl $I -H "authorization: ApiKey $SAM"                                                           # 200
//! curl -X POST $I -H "authorization: ApiKey $SAM" -H "$JSON" -d '{"title": "Me too"}'               # 403
//!
//! # Ada links contributor for Sam, on that project only. Now he may.
//! curl -X POST $S/acme.platform/links -H "authorization: ApiKey $ADA" -H "$JSON" \
//!   -d '{"template": "contributor", "resource": "acme.platform.web", "principal": {"kind": "user", "id": "sam"}}'
//! curl -X POST $I -H "authorization: ApiKey $SAM" -H "$JSON" -d '{"title": "Me too"}'               # 201
//!
//! # A key of Eve's, held to one project: it reads that project and nothing beside it.
//! EVE_WEB=$(mint eve --scope acme.platform.web --attr 'roles=["Engineer"]')
//! curl $I -H "authorization: ApiKey $EVE_WEB"                                                       # 200
//! ```
//!
//! `example_test.rs` runs all of this and the rest: the ceiling, a policy changed and a
//! broken one written while the service runs, a merge, and members removed.

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::domain::{Membership, PolicyLink, Scope, ValueKind};
use jenny::memory::Memory;
use jenny::port::{StorePolicyLinks, StoreScopes};
use jenny::rest::RestAdapter;
use jenny::rest::security::Authentication;
use jenny::security::AuthenticationConfig;
use jenny::server::JennyServer;
use jenny::{Authenticator, Authorizer};

use application::issues::Issues;
use domain::model::Issue;
use domain::port::IssueStore;

/// What an issue listing may sort and filter on.
const QUERYABLE: [(&str, ValueKind); 3] = [
    ("project", ValueKind::Text),
    ("title", ValueKind::Text),
    ("status", ValueKind::Text),
];

/// Wire the service together: driven adapters, use cases, driving adapters.
///
/// Shared by `main` and the end-to-end test, so the test exercises the real wiring.
fn build(mut server: JennyServer) -> Result<JennyServer> {
    // --- who is calling: signed keys from `security.signed_keys` ------------------------
    let keys = server.signed_keys().context(
        "this example authenticates with signed keys: set security.signed_keys, as \
         examples/scoped-policies/config.yaml does",
    )?;
    let authenticator: Arc<dyn Authenticator> =
        Arc::new(AuthenticationConfig::default().with_signed_keys_enabled(keys));
    // Also what guards the `scopes` endpoint group, which jenny serves once it is set.
    server.with_authenticator(authenticator.clone());

    // --- stored scopes and links, in memory ---------------------------------------------
    // Attached to the `security.policies` authorizer before `bind` loads its schema,
    // which must then declare `Scope` (section 2 above). The same `StoreScopes` is the
    // port the use cases read a project's place from: one tree for both.
    let scopes = StoreScopes::new(Memory::<Scope>::new(), Memory::<Membership>::new());
    server.with_scopes(scopes.clone())?;
    server.with_policy_links(StorePolicyLinks::new(Memory::<PolicyLink>::new()))?;
    // From `security.policies`: reloaded every `reload.interval` until shutdown.
    let authorizer: Arc<dyn Authorizer> = server
        .policies()
        .context("stored scopes need security.policies: see config.yaml")?
        .clone();

    // --- application --------------------------------------------------------------------
    let store: Arc<IssueStore> = Arc::new(Memory::<Issue>::new().queryable(QUERYABLE));
    let issues = Issues::new(store, Arc::new(scopes));

    // --- driving adapter: HTTP, behind authentication; Cedar asked by the use cases -----
    let rest = RestAdapter::new("tracker")?
        .describe("Issues of the projects of tenants and teams, under scoped Cedar policies")
        .mount(adapter::inbound::rest::issues(issues, authorizer))?
        .layer(Authentication::required(authenticator));

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
