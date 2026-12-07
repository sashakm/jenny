// Who may do what with reports. A request is allowed when one of these permits it and
// no forbid rules it out. Every attribute they read was resolved by jenny from the
// sources config.yaml declares (ADR-024): `principal.department` from the identity
// provider's token, `principal.claimed.*` from what the user set at /j/me/profile.

// A department reads its own reports. `department` is trusted: it comes from the
// token's `department` claim, which only a Keycloak admin can change (realm.json's user
// profile). A user who claims a department (`principal.claimed`) gets nothing from it:
// this policy never looks there, and the attribute schema would not even let them set
// one (`department` is not `user_editable`).
@id("department-readers")
permit (
  principal,
  action in [Action::"read-report", Action::"list-reports"],
  resource
)
when { principal has department && principal.department == resource.department };

// Admins read every department's reports. `admin` is a realm role in Keycloak, in the
// token's `roles` claim.
@id("admin-readers")
permit (
  principal in Role::"admin",
  action in [Action::"read-report", Action::"list-reports"],
  resource
);

// A department files its own reports...
@id("department-writers")
permit (principal, action == Action::"file-report", resource)
when { principal has department && principal.department == resource.department };

// ...under a name. A report is signed with its author's display name, which they set
// at /j/me/profile: without one, nobody files a report. A claimed value can be relied on
// for this, because requiring one grants nothing: anyone may claim any name, and the
// forbid only stops those who have not.
@id("signed-reports")
forbid (principal, action == Action::"file-report", resource)
unless { principal has claimed && principal.claimed has display_name };
