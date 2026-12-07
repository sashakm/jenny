// Templates: policies with slots, which grant nothing until someone links them. A link
// fills `?principal` (a user, or a scope: everyone in it) and `?resource` (the scope the
// link is made in, or one nested in it), through `POST /j/scopes/{id}/links`. Linking
// needs no Cedar, and cannot grant more than the template says, nor outside the scope
// it is made in (ADR-025).
//
// A template a delegate may link is a `permit`, marked `@delegable`, whose head says
// `resource in ?resource`. Anything else marked `@delegable` stops the policies from
// loading. `@description` is what delegates see, with the text, at `GET …/links`.
//
// Linking is authorized on the scope, never on the template: whoever may `link-policy`
// in a scope may link **every** `@delegable` template there, to any member of it,
// themselves included. So a team lead can make himself, or a member of his team,
// `tenant-admin` of that team (never of more than the team), and a tenant admin can
// hand out `tenant-admin` within the tenant. Make delegable only what you would let
// every delegate grant; keep the rest as templates without `@delegable`, or as
// policies. And as everyone in a tenant reads its issues (access.cedar), whoever may
// `add-member` anywhere in a tenant can let anyone read all of it.

// Write the issues of one project, for someone who may not otherwise: a team lead's
// way of letting a support engineer fix things in the one project they work on.
@id("contributor")
@delegable
@description("Read, file, edit and delete the issues of a project")
permit (
  principal in ?principal,
  action in [
    Action::"read-issue", Action::"list-issues", Action::"write-issue", Action::"delete-issue"
  ],
  resource in ?resource
);

// Lead a team: link and unlink templates within it. Linked by a tenant admin, on the
// team, for its lead.
@id("team-lead")
@delegable
@description("Delegate within a team: link and unlink templates in it")
permit (
  principal in ?principal,
  action in [Action::"link-policy", Action::"unlink-policy", Action::"read-policy-links"],
  resource in ?resource
);

// Run a tenant: create its teams and projects, manage their members, merge them, and
// delegate within it. Linked by the bootstrap admin, on the tenant, for its first
// admin. A tenant admin cannot reach another tenant, nor make a new one: a new root
// scope asks `create-scope` about itself, which is in no tenant. Nor may it move a scope
// (`PUT /j/scopes/{id}/parents`, `update-scope`): taking a team out of its tenant would
// make it a tenant of its own, out of every policy that covers the tenant. Moving
// scopes stays the bootstrap admin's.
@id("tenant-admin")
@delegable
@description("Administer a tenant: its scopes, members, merges and links")
permit (
  principal in ?principal,
  action in [
    Action::"create-scope", Action::"read-scope",
    Action::"delete-scope", Action::"add-member", Action::"remove-member",
    Action::"merge-scope",
    Action::"link-policy", Action::"unlink-policy", Action::"read-policy-links"
  ],
  resource in ?resource
);
