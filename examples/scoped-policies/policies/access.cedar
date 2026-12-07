// Who may do what with issues, as permits. A request is allowed when one of these (or a
// linked template, see delegable.cedar) permits it and no forbid (ceiling.cedar) rules
// it out. Edit this file while the service runs: within `security.policies.reload.interval`
// the new set is in force; a set that does not parse or validate is logged, and the last
// good one keeps answering.

// Everyone who belongs to a tenant reads its issues: a member of the issue's project,
// or of any scope above it. A member of a nested scope is `in` every scope above it, so
// "any scope above the project" reaches up to the tenant, and the tenant holds everyone
// who belongs anywhere in it. `resource.tenants` is the tenant above the issue's
// project (application/issues.rs fills it in): no tenant is named here, so a tenant
// created at runtime is covered at once.
@id("members-read")
permit (
  principal,
  action in [Action::"read-issue", Action::"list-issues"],
  resource
)
when { principal in resource.tenants };

// Engineers write the issues of their team: file, edit, close and delete them. "Their
// team" is the scope directly above the issue's project; a member of one of the team's
// projects is in the team too. The role comes with the caller's key, so membership alone
// grants a reader, and a team lead can still delegate writing to someone without the
// role (the `contributor` template).
@id("engineers-write")
permit (
  principal in Role::"Engineer",
  action in [Action::"write-issue", Action::"delete-issue"],
  resource
)
when { principal in resource.teams };

// The bootstrap admin: whoever holds `Admin`, from a key the operator mints with the
// service's own binary (`keys mint --attr 'roles=["Admin"]'`). It creates the tenants,
// links `tenant-admin` for their first admin, and can do anything else, short of what a
// forbid rules out.
@id("admins")
permit (principal in Role::"Admin", action, resource);
