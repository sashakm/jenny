+++
title = "Tutorials"
description = "How building a jenny service feels: a first service in about fifteen minutes, then a multi-tenant helpdesk on Postgres, NATS and object storage."
sort_by = "weight"
template = "section.html"
page_template = "page.html"
+++

Two ways in. **Your first service** starts from `cargo jenny new` and changes a rule and a
field of what it generates. **A multi-tenant helpdesk** walks through a service with
tenants, stored scopes, Cedar policies, an outbox, a JetStream consumer, attachments,
signed API keys and a leased task, one chapter per piece.

Every snippet of Rust, YAML and Cedar on these pages is quoted from an example that CI
compiles and tests: [`examples/basic`](https://github.com/sashakm/jenny/tree/main/examples/basic)
and [`examples/helpdesk`](https://github.com/sashakm/jenny/tree/main/examples/helpdesk).
The caption above each one links the lines it comes from, and a snippet whose source
region disappeared breaks the site's build instead of going stale; one whose code
changed shows the new code.
