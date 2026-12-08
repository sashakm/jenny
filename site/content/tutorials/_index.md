+++
title = "Tutorials"
description = "How building a jenny service feels: a first service in about fifteen minutes, a multi-tenant helpdesk on Postgres, NATS and object storage, and one service answering JSON, protobuf and gRPC."
sort_by = "weight"
template = "section.html"
page_template = "page.html"
+++

Three ways in. **Your first service** starts from `cargo jenny new` and changes a rule and a
field of what it generates. **A multi-tenant helpdesk** walks through a service with
tenants, stored scopes, Cedar policies, an outbox, a JetStream consumer, attachments,
signed API keys and a leased task, one chapter per piece. **One service, three
protocols** serves one set of use cases as HTTP with JSON, HTTP with protobuf and gRPC,
with the DTO as the contract and a test across them.

Every snippet of Rust, YAML and Cedar on these pages is quoted from an example that CI
compiles and tests: [`examples/basic`](https://github.com/sashakm/jenny/tree/main/examples/basic),
[`examples/helpdesk`](https://github.com/sashakm/jenny/tree/main/examples/helpdesk)
and [`examples/multi-protocol`](https://github.com/sashakm/jenny/tree/main/examples/multi-protocol).
The caption above each one links the lines it comes from, and a snippet whose source
region disappeared breaks the site's build instead of going stale; one whose code
changed shows the new code.
