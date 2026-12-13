+++
title = "REST"
description = "Routes as plain functions, two modes, conditional requests, and one error shape."
weight = 30
+++

A driving adapter is a function that returns `Routes`; there is no trait to implement.
A handler extracts, converts the DTO into a domain command (the `TryFrom` *is* the input
validation) and calls the use case. `#[derive(Dto)]` turns field attributes into both
`Validate` and, with `openapi`, the schema, so the documentation cannot drift from what
the code enforces.

An adapter is plainly representational: `PUT` replaces, `PATCH` is `405`. With
`.accept_json_patch()?` it also takes RFC 6902 JSON Patch on every route that has a
`GET` and a `PUT`, derived from those two, so there is no `PATCH` handler to write and
a patch gets the `PUT`'s validation and use case.

```rust
async fn update(State(notes): State<Notes>, Path(id): Path<Uuid>,
                IfMatch(expected): IfMatch, cx: Ctx, Body(dto): Body<NoteRequest>)
    -> ApiResult<StatusCode>
{
    notes.edit(NoteId::from_uuid(id), dto.try_into()?, expected, &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}
```

`Versioned` sends the store version as the `ETag`, `IfMatch` hands `If-Match` to the use
case, and a stale write is `412`. A write without `If-Match` that loses a race to
another is `409`, never an overwrite: the client retries it. A request that a domain
rule refuses, well formed as it is, is `DomainError::Unprocessable`, `422`. Every
failure a client can provoke is an RFC 9457 problem document whose `instance` is the
request id you find in the logs and traces: 404s and 405s included, and a query or path
segment that does not parse, through `jenny::rest::Query` and `Path`.

## Go deeper

- API docs: [`jenny-rest`](https://docs.rs/jenny-rest/latest/jenny_rest/):
  [`RestAdapter`](https://docs.rs/jenny-rest/latest/jenny_rest/struct.RestAdapter.html),
  [`Routes`](https://docs.rs/jenny-rest/latest/jenny_rest/struct.Routes.html),
  [`Problem`](https://docs.rs/jenny-rest/latest/jenny_rest/struct.Problem.html),
  [`#[derive(Dto)]`](https://docs.rs/jenny/latest/jenny/derive.Dto.html)
- Decisions: [ADR-005 the HTTP adapter](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-005-http-adapter.md),
  [ADR-014 JSON Patch and conditional requests](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-014-json-patch-and-conditional-requests.md)
- Examples: [`basic`](https://github.com/sashakm/jenny/tree/main/examples/basic),
  [`feature-flags`](https://github.com/sashakm/jenny/tree/main/examples/feature-flags)
  (`ETag` and `If-Match`)
