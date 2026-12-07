// ANCHOR: policies
// Who may do what in the helpdesk. Every grant goes through a scope membership: no
// policy names a tenant or a team, so one created at runtime is covered at once, and
// no policy names a path (ADR-011). Edit this file while the service runs: within
// `security.policies.reload.interval` the new set is in force.

// Agents work the tickets of their teams: an agent is a member of a team's scope, and a
// ticket is inside its team's scope.
@id("agents")
permit (
  principal in Role::"Agent",
  action in [
    Action::"ticket.open", Action::"ticket.read", Action::"ticket.list",
    Action::"ticket.update", Action::"ticket.comment", Action::"ticket.escalate",
    Action::"ticket.resolve", Action::"ticket.attach", Action::"agent.list"
  ],
  resource
)
when { principal in resource.team };

// A tenant admin, a member of the tenant's admin scope `<tenant>.admins`, does
// everything in the tenant, across its teams: tickets and rosters. The operator grants
// it per tenant; no role in a token does, so an agent of one team is never an admin of
// its tenant by what their identity provider says.
@id("tenant-admins")
permit (
  principal is User,
  action in [
    Action::"ticket.open", Action::"ticket.read", Action::"ticket.list",
    Action::"ticket.update", Action::"ticket.comment", Action::"ticket.escalate",
    Action::"ticket.resolve", Action::"ticket.attach",
    Action::"agent.manage", Action::"agent.list"
  ],
  resource
)
when { principal in resource.admins };

// An integration (a CRM, a monitoring system) opens tickets in the tenants it is a
// member of, and reads them. Its signed key may hold it to less (ADR-023): one
// tenant's scope, `ticket.open` only.
@id("integrations")
permit (
  principal in Role::"Integration",
  action in [Action::"ticket.open", Action::"ticket.read"],
  resource
)
when { principal in resource.tenant };

// The SLA task escalates overdue tickets, whichever tenant they are in, and does
// nothing else.
@id("sla-escalation")
permit (
  principal == System::"helpdesk/tasks",
  action == Action::"ticket.escalate",
  resource
);

// The notifier reads the escalated ticket to tell its team.
@id("escalation-notices")
permit (
  principal == System::"helpdesk/events",
  action == Action::"ticket.notify",
  resource
);

// Operators run the platform: they create tenants and teams, manage their members, and
// revoke integrations' keys. They read no ticket.
@id("operators")
permit (
  principal in Role::"Operator",
  action in [
    Action::"create-scope", Action::"read-scope", Action::"update-scope",
    Action::"delete-scope", Action::"add-member", Action::"remove-member",
    Action::"revoke-key"
  ],
  resource
);

// The ceiling: nobody reaches across tenants, whatever a permit above grants or a role
// someone holds. A forbid overrides every permit.
@id("tenant-boundary")
forbid (
  principal is User,
  action in [
    Action::"ticket.open", Action::"ticket.read", Action::"ticket.list",
    Action::"ticket.update", Action::"ticket.comment", Action::"ticket.escalate",
    Action::"ticket.resolve", Action::"ticket.attach",
    Action::"agent.manage", Action::"agent.list"
  ],
  resource
)
unless { principal in resource.tenant };
// ANCHOR_END: policies
