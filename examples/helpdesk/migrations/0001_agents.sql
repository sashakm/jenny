-- The helpdesk's own schema. The runtime runs this (`Postgres::migrate`) before it creates
-- jenny's tables (the tickets', the notifications', the scopes', the outbox, the leases,
-- the revoked keys) and before it serves, under sqlx's lock, once per database.

-- Agents are a `PgTable`: the table is the service's, so a migration makes it. A column
-- per field of `Agent`, named the same, plus the `version` every store needs. Other
-- tools (a roster, a staffing report) read it as it is. One row per person per team:
-- `id` is `<team>/<principal>`, so one tenant's roster never holds another's row.
-- ANCHOR: table
CREATE TABLE agents (
    id         text        PRIMARY KEY,
    version    bigint      NOT NULL CHECK (version > 0),
    principal  text        NOT NULL,
    team       text        NOT NULL,
    name       text        NOT NULL CHECK (btrim(name) <> ''),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (team, principal)
);
-- ANCHOR_END: table

-- A team's roster is what the notifier reads for every escalation.
CREATE INDEX agents_team ON agents (team, name);
