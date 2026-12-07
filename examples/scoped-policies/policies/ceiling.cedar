// The ceiling: what nobody may do, whatever a permit or a linked template grants. In
// Cedar a forbid overrides every permit, so nothing a delegate links reaches past these.
// Only admins write this file; delegates never see it (ADR-025, Decisions 6).

// Archived projects keep their issues: no one deletes them, not even an `Admin`. A
// project is archived by naming it here, and a policy that names a scope also keeps it
// from being merged away (ADR-025, Decisions 7): the forbid would silently stop
// covering its issues.
@id("archived")
forbid (
  principal,
  action == Action::"delete-issue",
  resource in Scope::"acme.platform.legacy"
);
