+++
title = "Aggregates, stores and use cases"
description = "Invariants in the types, every save versioned, and a use case that reads like the business rule."
weight = 20
+++

An aggregate is a plain struct that derives serde and `Aggregate`. Its value objects
deserialise through their constructors, so a store needs no mapping code, and stored
data that breaks an invariant fails to load instead of becoming a state the domain
would never build.

Use cases hold a `Store<A>` and never see which one. `change` is load, apply a domain
method, save with a compare-and-swap on the version, in one call; `.expecting(…)` turns
a client's `If-Match` into a precondition, and `.raising(…)` publishes the events the
domain method returned *with* the write. Queries in the domain's own language go on a
port that extends `Store`, never on `Store` itself.

```rust
#[jenny::use_cases]                  // a span and a duration metric per method
impl Notes {
    pub async fn edit(&self, id: NoteId, cmd: EditNote, expected: Option<Version>,
                      cx: &Context) -> DomainResult<()> {
        self.notes
            .change(&id, |note| note.edit(cmd.title, cmd.body))
            .expecting(expected)     // 412 when someone saved in between
            .raising(&self.events, cx)
            .announcing_changes()    // also `note.updated`, with the JSON Patch
            .await?;
        Ok(())
    }
}
```

`#[use_cases]` only wraps the bodies: it adds observation and generates nothing else.

## Go deeper

- API docs: [`Store`](https://docs.rs/jenny/latest/jenny/port/trait.Store.html),
  [`StoreExt`](https://docs.rs/jenny/latest/jenny/port/trait.StoreExt.html),
  [`#[derive(Aggregate)]`](https://docs.rs/jenny/latest/jenny/derive.Aggregate.html),
  [`#[use_cases]`](https://docs.rs/jenny/latest/jenny/attr.use_cases.html),
  [`Context`](https://docs.rs/jenny/latest/jenny/port/struct.Context.html)
- Decision: [ADR-012 aggregates, stores and use cases](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-012-aggregates-stores-and-use-cases.md)
- Example: [`basic`](https://github.com/sashakm/jenny/tree/main/examples/basic) for one
  resource, [`kitchen-sink`](https://github.com/sashakm/jenny/tree/main/examples/kitchen-sink)
  for the notes above
