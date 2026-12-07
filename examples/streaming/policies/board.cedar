// Who may do what on the board. A key's `roles` attribute makes its owner a member of
// `Role::"<name>"` (`keys mint --attr 'roles=["Editor"]'`).
//
// Opening a stream asks twice: the gate, about the route or the gRPC method, like any
// request; then `subscribe`, about what the stream follows: `Board::"<id>"` for a board's
// events (SSE, WebSocket, `Watch`), `Card::"<id>"` within its board for a live card. No
// route grant covers `subscribe`, so it is granted here on purpose (ADR-022).
//
// A move asks a third time, in the use case: `move-card` on the card. No gate sees a
// WebSocket message, so that check is what stops a viewer's socket from moving cards.

// Editors use the whole API, over REST and gRPC.
@id("editors")
permit (principal in Role::"Editor", action, resource in Adapter::"urn:board");

@id("editors-move")
permit (principal in Role::"Editor", action == Action::"move-card", resource);

// Viewers read: every GET (the streams and the WebSocket handshake are GETs), and the
// gRPC streams.
@id("viewers")
permit (principal in Role::"Viewer", action == Action::"GET", resource in Adapter::"urn:board");

@id("viewers-grpc")
permit (
  principal in Role::"Viewer",
  action in [Action::"/boards.v1.Boards/Watch", Action::"/boards.v1.Boards/WatchCard"],
  resource in Adapter::"urn:board"
);

// Auditors read every card, and follow nothing: no `subscribe` for them.
@id("auditors")
permit (principal in Role::"Auditor", action == Action::"GET", resource in Adapter::"urn:board");

// Editors and viewers follow any board and any card.
@id("editors-follow")
permit (principal in Role::"Editor", action == Action::"subscribe", resource);

@id("viewers-follow")
permit (principal in Role::"Viewer", action == Action::"subscribe", resource);
