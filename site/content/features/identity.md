+++
title = "Identity attributes and profiles"
description = "Declare which attributes a principal has, where each comes from, and keep what users say about themselves apart."
weight = 85
+++

By default every claim of a token lands in the principal, and in Cedar. That is
convenient until a policy trusts a claim the user could set themselves. With an
attribute schema, only the declared attributes reach the principal, each typed and taken
from the first source that applies: a claim, the provider's `userinfo`, a stored
profile or a client certificate's field. What users say about themselves is kept apart,
as `principal.claimed.<name>`, so a policy can never mistake it for a trusted value.

```yaml
security:
  identity:
    attributes:
      roles:
        type: { set: string }
        from: [{ claim: realm_access.roles }, { claim: groups }]
      department:
        type: string
        from: [{ claim: dept }, { profile: department }]
        on_api_key: reread               # a key reads the stored value when it is used
      display_name:
        type: string
        user_editable: true              # only ever principal.claimed.display_name
```

Cedar's `User` type is generated from the same declaration. Profiles are stored in any
store, with no user tables and no sign-up; users edit their own `user_editable`
attributes at `/j/me/profile`, and admins write the rest through `server.user_profiles()`
from routes of their own.

## Go deeper

- API docs: [`identity`](https://docs.rs/jenny-security/latest/jenny_security/identity/index.html),
  [`profiles`](https://docs.rs/jenny-security/latest/jenny_security/profiles/index.html)
- Decision: [ADR-024 identity attributes](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-024-identity-attributes.md)
- Example: [`identity`](https://github.com/sashakm/jenny/tree/main/examples/identity)
  (Keycloak, `userinfo`, stored profiles, introspection)
