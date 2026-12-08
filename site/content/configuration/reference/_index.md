+++
title = "Reference"
description = "One page per top-level section of a jenny service's configuration, and the complete reference file they quote."
weight = 20
sort_by = "weight"
template = "section.html"
page_template = "page.html"
+++

Each page lists every key of one top-level section: its type, its default, the cargo
feature of `jenny` it needs, and what it does. The examples are regions of
`reference.yaml`, below in full: a configuration using every section and as many keys as
can be set together, which `crates/jenny-server/tests/configuration_reference.rs` loads
with every feature on. Its paths, URLs and secrets are placeholders.

Types are written as YAML sees them: a *string*, an *integer*, a *boolean*, a *list* or
a *map*; a *path* is a string naming a file; a *duration* is a whole number of seconds
or a string such as `30s`, `5m`, `1h` or `30d`. Keys marked *seconds* take a whole
number only. A key with no default is unset until you set it, and the page says what
unset means.

{{ <code path="site/content/configuration/reference.yaml" anchor="reference" /> }}
