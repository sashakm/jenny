// Who may do what in the `kitchen-sink` example, once keys are required. Loaded through
// `security.policies` (see config.yaml) and reloaded while the service runs: edit this
// file and the next look, within `security.policies.reload.interval`, applies it; a
// version that does not parse or validate is logged and the previous one stays.
//
// A `Writer` may use the notes API, anyone with an `example.com` email may read it (a
// verified one, with `security.identity` in config.yaml; without it, any `email` claim
// counts), an `Admin` may mint keys (`POST /j/keys`) and revoke anyone's
// (`DELETE /j/keys/{jti}`; an owner may always revoke their own).
//
// With `security.identity`: anyone who has given a display name may read, which is all
// a value the user typed is good for; the `editorial` department, which only an admin
// can write, may do everything; everyone reads and sets their own profile, and an
// `Admin` writes anyone's: past the HTTP gate of the admin route (`profile-route`), and
// past the use case's own `write-profile` (`profiles`).
//
// entities.json puts the notes resource in `Scope::"notes"`, so a key scoped to `notes`
// reaches it and a key scoped to anything else does not. Declared there, it replaces the
// entity the request would bring, so it names the adapter as a parent too.
//
// With `security.scopes`, scopes are stored too, and nest (ADR-025): a member of
// `notes`, or of a scope nested in it, may read the notes (`scope-members`), and an
// `Admin` manages scopes and their members at `/j/scopes` (`scope-admins`).
//
// With `streams`, the notes' event streams (ADR-022): opening one passes the gate like a
// `GET`, then asks `subscribe` about the note (`GET /api/notes/{id}/events`, and its
// patches at `GET /api/notes/{id}/changes`), which is in
// `Scope::"notes"`, or about the scope a client names (`GET /api/notes/events?scope=…`).
// No route grant covers `subscribe`, so a reader may `GET` every note and still follow
// none: a `Writer` follows the notes of `Scope::"notes"` (`stream-followers`). With
// `grpc`, the same check opens `/notes.v1.Notes/WatchEvents` and `/notes.v1.Notes/Watch`
// once the gate has allowed the method (the `writers` above).
//
// With `websocket`, a note's socket (`GET /api/notes/{id}/socket`) opens through the same
// gate and `subscribe` check. Its messages pass no gate: the `rename` use case asks about
// action `rename` on `Note::"<id>"`, in its scope, for each one (`note-renamers`).
//
// And delegation through templates (ADR-025): entities.json puts the notes in
// `Scope::"shared"` too, where being a member grants nothing by itself. A `Delegate`
// there links `scope-reader` for a member at `/j/scopes/shared/links`, who may then read
// the notes, and unlinks it again (`delegates`); an `Admin` may do so in any scope.

@id("writers")
permit (principal in Role::"Writer", action, resource in Adapter::"urn:my-notes");

@id("readers")
permit (principal, action == Action::"GET", resource in Adapter::"urn:my-notes")
when { principal has email && principal.email like "*@example.com" };

// Over gRPC each method is an action of its own, `/<service>/<method>`, on the same
// `Resource::"urn:my-notes:notes"` as the REST routes (ADR-021): the readers may `Get`
// and `List` the notes there, and not `Create` or `Update` them. The `writers` above
// cover both protocols, since they name no action.
@id("grpc-readers")
permit (
  principal,
  action in [Action::"/notes.v1.Notes/Get", Action::"/notes.v1.Notes/List"],
  resource in Resource::"urn:my-notes:notes"
)
when { principal has email && principal.email like "*@example.com" };

// For the demonstration: what a user typed reaches a policy only as
// `principal.claimed.<name>`. Grant on it only what anyone may claim for themselves.
@id("named-readers")
permit (principal, action == Action::"GET", resource in Adapter::"urn:my-notes")
when { principal has claimed && principal.claimed has display_name };

@id("editors")
permit (principal, action, resource in Adapter::"urn:my-notes")
when { principal has department && principal.department == "editorial" };

@id("scope-members")
permit (principal, action == Action::"GET", resource in Adapter::"urn:my-notes")
when { principal in Scope::"notes" && resource in Scope::"notes" };

@id("stream-followers")
permit (principal in Role::"Writer", action == Action::"subscribe", resource in Scope::"notes");

@id("note-renamers")
permit (principal in Role::"Writer", action == Action::"rename", resource in Scope::"notes");

@id("scope-admins")
permit (
  principal in Role::"Admin",
  action in [
    Action::"create-scope", Action::"read-scope", Action::"update-scope",
    Action::"delete-scope", Action::"add-member", Action::"remove-member", Action::"merge-scope",
    Action::"link-policy", Action::"unlink-policy", Action::"read-policy-links"
  ],
  resource is Scope
);

// A template, not a policy: it grants nothing until a delegate links it, filling
// `?principal` (a user, or a scope's members) and `?resource` (the delegate's scope, or
// one nested in it). Only a `permit` whose head says `resource in ?resource` may be
// `@delegable`; anything else stops the policies from loading.
@id("scope-reader")
@delegable
@description("Read the notes of a scope")
permit (principal in ?principal, action == Action::"GET", resource in ?resource);

@id("delegates")
permit (
  principal in Role::"Delegate",
  action in [Action::"link-policy", Action::"unlink-policy", Action::"read-policy-links"],
  resource in Scope::"shared"
);

@id("own-profile")
permit (principal, action in [Action::"read-own-profile", Action::"write-own-profile"], resource);

@id("profiles")
permit (principal in Role::"Admin", action == Action::"write-profile", resource);

@id("profile-route")
permit (principal in Role::"Admin", action == Action::"PUT", resource in Resource::"urn:my-notes:profiles");

@id("minting")
permit (principal in Role::"Admin", action == Action::"mint-key", resource);

@id("revoking")
permit (principal in Role::"Admin", action == Action::"revoke-key", resource);
