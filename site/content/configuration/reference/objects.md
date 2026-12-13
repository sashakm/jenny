+++
title = "objects"
description = "Where blobs live: S3 and compatibles, a directory, or memory, and object_store's options."
weight = 80
+++

With jenny's `objects` feature; ignored without it.

{{ <code path="site/content/configuration/reference.yaml" anchor="objects" /> }}

| Key | Type | Default | Feature | |
|---|---|---|---|---|
| `objects.url` | string | unset | `objects` | `s3://bucket[/prefix]`, `file:///absolute/directory` or `memory://`. Unset, there is no object store and `server.objects()` is `None`. |
| `objects.options` | map of strings | `{}` | `objects` | `object_store`'s options for the URL's backend, by their documented names. For S3: `endpoint`, `region`, `access_key_id`, `secret_access_key`, `allow_http`, `conditional_put`, … Values are strings (`allow_http: "true"`). Never logged. Set secrets with `JENNY__OBJECTS__OPTIONS__SECRET_ACCESS_KEY`, or the standard `AWS_*` variables, which S3 reads too. |

**Conditional writes** (`put_if_absent`, `put_if_match`) are off over S3 until
`conditional_put: etag` (or `AWS_CONDITIONAL_PUT=etag`) turns them on, and refused until
then: a server that ignored their headers would overwrite silently. AWS S3 and the
compatible servers jenny is tested against honour them. `file://` supports
`put_if_absent` only, `memory://` both.

**Content types** are kept by S3 and `memory://`. `file://` keeps the bytes only: a blob
written with a content type is stored without it and read back with none.

On AWS the URL is often enough: the SDK's usual chain (environment, the pod's role)
supplies credentials. Readiness lists the bucket. See
[storage](@/features/storage.md).
