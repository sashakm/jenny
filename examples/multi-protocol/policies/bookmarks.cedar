// Who may do what with bookmarks, over HTTP and gRPC alike. A key's `roles` attribute
// makes its owner a member of `Role::"<name>"` (`keys mint --attr 'roles=["admin"]'`).
//
// What Cedar is asked about, for each protocol (ADR-011, ADR-021):
//
//   REST  action   Action::"DELETE"                             (the HTTP method)
//         resource Route::"/api/bookmarks/{id}"                 (the matched template)
//   gRPC  action   Action::"/bookmarks.v1.Bookmarks/Delete"     (the method's path)
//         resource GrpcService::"bookmarks.v1.Bookmarks"
//
// and both resources are in `Resource::"urn:bookmarks:bookmarks"`, in
// `Adapter::"urn:bookmarks"`, because main.rs mounts the routes and the service under
// the same names. So a policy on `resource in Resource::"urn:bookmarks:bookmarks"`
// covers both protocols, as the two below do.

// ANCHOR: policies
// Anyone with a valid key reads, lists, creates and updates bookmarks, over either
// protocol. Deleting is the one thing left out.
@id("members")
permit (principal, action, resource in Resource::"urn:bookmarks:bookmarks")
unless { action in [Action::"DELETE", Action::"/bookmarks.v1.Bookmarks/Delete"] };

// Only admins delete, again over either protocol.
@id("admins-delete")
permit (
  principal in Role::"admin",
  action in [Action::"DELETE", Action::"/bookmarks.v1.Bookmarks/Delete"],
  resource in Resource::"urn:bookmarks:bookmarks"
);
// ANCHOR_END: policies
