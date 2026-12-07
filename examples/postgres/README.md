# The `postgres` example

A small shop that keeps every piece of state it has in one Postgres.

```text
domain/            products and orders, their rules and events, the ports they need
application/       the use cases
adapter/
  inbound/rest     HTTP in
  inbound/events   `order.placed` from the bus, as the outbox relay delivers it
  inbound/tasks    the clock in: cancel orders left unpaid
  outbound/orders  the orders' store, with the one query the domain asks of it
migrations/        the shop's own schema, run before serving
main.rs            the composition root
```

Everything is in the database: products, orders, the events raised with them (in
the outbox, until the relay forwards them), the task's leases and the schema's
migrations. There is no NATS: the `messaging` feature is here only for the
in-process bus the outbox relays to, and nothing falls back to memory: without a
database URL the service does not start.

Placing an order checks the stock and leaves it as it is: taking from it would be a
write to every product ordered, beside the order's own, and this example keeps to one
write per request.

**A table or documents?** Products are a `PgTable` (`jenny::persistence`),
a column per field: their shape is fixed, they are queried by column, and other
tools (a stock report, a BI tool, a join of your own) read them. Orders are
`PgDocuments` (`jenny::persistence`), one `jsonb` document each: an
aggregate whose shape evolves with the code, where a new field is a change to a
struct, not a migration. Both are a `Store`, versioned on every save, and listings
filter and sort in the database through the same allowlist.

Run it:

```sh
docker run -d --rm -p 5432:5432 -e POSTGRES_PASSWORD=shop postgres:18
JENNY__PERSISTENCE__POSTGRES__URL=postgres://postgres:shop@localhost/postgres \
  cargo run --example postgres --features server,persistence,messaging -- \
  --config-path examples/postgres/config.yaml
```

Then:

```sh
TEAPOT=$(curl -sX POST localhost:8000/api/products -H 'content-type: application/json' \
  -d '{"name": "Teapot", "price_cents": 2500, "stock": 3}' | jq -r .id)
curl 'localhost:8000/api/products?filter=name:contains:tea&sort=-price_cents'
ORDER=$(curl -sX POST localhost:8000/api/orders -H 'content-type: application/json' \
  -d "{\"lines\": [{\"product\": \"$TEAPOT\", \"quantity\": 2}]}" | jq -r .id)
curl -X POST localhost:8000/api/orders -H 'content-type: application/json' \
  -d "{\"lines\": [{\"product\": \"$TEAPOT\", \"quantity\": 4}]}"   # 409: only 3 in stock
curl -X POST localhost:8000/api/orders/$ORDER/pay                     # 204, then 409
curl 'localhost:8000/api/orders?filter=status:eq:paid'
```

## Test it

```sh
just test-postgres
```

The recipe starts a disposable Postgres 18 and runs
`cargo test -p jenny --features server,persistence,messaging --example postgres`
against it. Without `JENNY_TEST_POSTGRES_URL` (or
`JENNY__PERSISTENCE__POSTGRES__URL`) the test prints "skipping" and passes, except
under `CI`.
