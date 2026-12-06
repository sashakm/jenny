-- The shop's own schema. The runtime runs this (`Postgres::migrate`) before it creates
-- jenny's tables and before it serves, under sqlx's lock, once per database.

-- Products are a `PgTable`: the table is the service's, so a migration makes it. A
-- column per field of `Product`, named the same, plus the `version` every store needs.
-- Postgres converts between the aggregate's JSON and these types; the checks hold
-- whatever tool writes here.
CREATE TABLE products (
    id          uuid        PRIMARY KEY,
    version     bigint      NOT NULL CHECK (version > 0),
    name        text        NOT NULL,
    price_cents bigint      NOT NULL CHECK (price_cents >= 0),
    stock       bigint      NOT NULL CHECK (stock >= 0),
    created_at  timestamptz NOT NULL DEFAULT now()
);

-- Orders are a `PgDocuments`, whose table jenny creates after the migrations. The
-- cancellation task's index needs it now, so it is created here first, in the shape
-- `PgDocuments::schema()` gives; jenny's `CREATE TABLE IF NOT EXISTS` then finds it.
CREATE TABLE IF NOT EXISTS orders (
    id         text        PRIMARY KEY,
    version    bigint      NOT NULL CHECK (version > 0),
    document   jsonb       NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- Only placed (unpaid) orders, so the task reads those and not every order ever taken.
CREATE INDEX orders_unpaid ON orders (id) WHERE document ->> 'status' = 'placed';
