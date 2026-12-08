+++
title = "Configuration"
description = "Every key the jenny runtime reads, with its type, default, the feature it needs and an example, and recipes for running a service locally, in production and on Kubernetes."
sort_by = "weight"
template = "section.html"
page_template = "page.html"
+++

A jenny service is configured by one YAML file, overridden by `JENNY__…` environment
variables and a few flags. [How configuration works](@/configuration/how-it-works.md)
explains the layers, the variables' names, where secrets go and what stops the service
at startup. The [reference](@/configuration/reference/_index.md) has a page per top-level
section, every key with its type, default and the cargo feature it needs, and the
[recipes](@/configuration/recipes.md) put them together for a laptop, a production
deployment, a TLS-terminating proxy and Kubernetes.

The reference's examples come from one file,
[`reference.yaml`](https://github.com/sashakm/jenny/blob/main/site/content/configuration/reference.yaml),
a complete configuration that a test of the runtime loads with every feature on: a key
renamed or removed in the code fails that test until the file, and so this guide,
follows.
