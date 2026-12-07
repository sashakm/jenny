+++
title = "jenny"
template = "index.html"

[extra]
tagline = "A pragmatic hexagonal webservice framework for Rust. You write the domain and its use cases; jenny brings REST, gRPC, events, storage, security and the runtime as adapters that plug in around them."
+++

## A taste

A resource, a use case and its route. The aggregate keeps its own rules; the use case
loads, changes and saves it with a version check, raising its event with the write; the
route only translates HTTP into that call.

```rust
#[derive(Clone, Serialize, Deserialize, Aggregate)]        // domain/model/item.rs
pub struct Item { id: ItemId, name: ItemName, archived: bool }

impl Item {
    pub fn archive(&mut self) -> DomainResult<ItemArchived> {
        if self.archived { return Err(DomainError::conflict("already archived")); }
        self.archived = true;
        Ok(ItemArchived { id: self.id })
    }
}

#[jenny::use_cases]                                          // application/item.rs
impl Items {
    pub async fn archive(&self, id: ItemId, cx: &Context) -> DomainResult<()> {
        self.store.change(&id, Item::archive).raising(&self.events, cx).await?;
        Ok(())
    }
}

async fn archive(State(items): State<Items>, Path(id): Path<Uuid>, cx: Ctx)
    -> ApiResult<StatusCode> {                               // adapter/inbound/rest
    items.archive(ItemId::from_uuid(id), &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}
```

`Routes::new("items").post("/items/{id}/archive", archive)` mounts it, and the same use
case answers gRPC, a JetStream message or a scheduled task unchanged.

## Start a project

```sh
cargo install cargo-jenny
cargo jenny new my-notes --features persistence,messaging
cd my-notes && cargo test          # it compiles and passes from the first minute
cargo jenny dev                    # the service and its Postgres and NATS, in containers
```

## Where next

- [Features](@/features/_index.md): what jenny does, area by area
- Tutorials: [Your first service](@/tutorials/first-service.md), from `cargo jenny new`
  in about fifteen minutes, and [A multi-tenant helpdesk](@/tutorials/helpdesk/_index.md),
  on Postgres, NATS and object storage
- [Configuration](@/configuration/_index.md): every key the runtime reads
- [Coming](@/coming.md): the roadmap, not built yet
- [API docs](https://docs.rs/jenny/latest/jenny/) on docs.rs
- [The repository](https://github.com/sashakm/jenny) on GitHub
- [Architecture decisions](https://github.com/sashakm/jenny/tree/main/docs/adr): 34 ADRs,
  starting with [ADR-001](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-001-hexagonal-layering.md)
- [Examples](https://github.com/sashakm/jenny/tree/main/examples): from `basic` to the
  integrated `helpdesk`
