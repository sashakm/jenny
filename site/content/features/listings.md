+++
title = "Listings and criteria"
description = "Paging, sorting and filtering, parsed once, validated against an allowlist, executed by every store."
weight = 40
+++

Every collection endpoint needs paging, sorting and filtering, and every hand-rolled
version is a chance to put a client's string into SQL. jenny parses them once, in the
`Listing` extractor, into `Criteria`:

```text
GET /api/notes?page=2&page_size=20
              &sort=-created_at&sort=title
              &filter=status:eq:active&filter=title:contains:milk
```

Filter paths are attacker-controlled, so nothing runs one without an allowlist. Every
store takes the queryable paths with their value kinds before it lists anything
(`priority:gt:banana` is a 400), and the SQL translator for a hand-written Postgres port
takes the allowlist as a required argument: identifiers come from it, values are always
bound.

```rust
let columns = Columns::new("id", [                 // `id` breaks ties, so pages
    ("title",      "title",      ValueKind::Text),   // never overlap or skip rows
    ("created_at", "created_at", ValueKind::Timestamp),
]);
let sql = SqlCriteria::build(&criteria, &columns)?;
```

Every listing is paged (50 by default, at most 1000), so a growing table never turns one
request into a full scan. Memory, NATS and Postgres stores evaluate the same criteria,
and gRPC takes the same filter syntax in string fields.

## Go deeper

- API docs: [`Criteria`](https://docs.rs/jenny/latest/jenny/domain/struct.Criteria.html),
  [`Listing`](https://docs.rs/jenny-rest/latest/jenny_rest/struct.Listing.html),
  [`SqlCriteria`](https://docs.rs/jenny-persistence/latest/jenny_persistence/struct.SqlCriteria.html)
- Decision: [ADR-010 listing criteria](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-010-listing-criteria.md)
- Example: [`basic`](https://github.com/sashakm/jenny/tree/main/examples/basic)
  (`GET /api/items?sort=-name&filter=name:contains:shop`)
