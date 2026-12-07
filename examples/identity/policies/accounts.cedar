// What jenny's own endpoint groups ask about.

// Everyone reads and sets their own profile (`GET`/`PATCH /j/me/profile`): only the
// attributes the schema marks `user_editable` (display_name, timezone); anything else
// is refused with 422 before Cedar is asked.
@id("own-profile")
permit (
  principal,
  action in [Action::"read-own-profile", Action::"write-own-profile"],
  resource
);

// Admins mint signed keys for themselves, for scripts (`POST /j/keys`): a key owned by
// the caller, carrying a snapshot of their attributes. jenny refuses a caller who
// presents a signed key before Cedar is asked, so a key never mints another.
@id("minting")
permit (principal in Role::"admin", action == Action::"mint-key", resource);

// ...and revoke them by `jti` alone (`DELETE /j/keys/{jti}` with `expires_at`). Whoever
// presents a key in full may always revoke it.
@id("revoking")
permit (principal in Role::"admin", action == Action::"revoke-key", resource);
