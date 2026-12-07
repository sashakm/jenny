+++
title = "5. Attachments in object storage"
description = "Files go through the Blobs port to S3, keyed under their ticket, authorized like the ticket, and served so a browser never renders them."
weight = 50
+++

A screenshot or a log file is not a field of a ticket. Kept in the `jsonb` document it
would bloat every read of the ticket, and in a table it would be a database doing a
file server's job. So attachments are files, in object storage (S3 or a compatible
store), through jenny's `Blobs` port: the domain says "a file under this key", and
`main.rs` decides it is S3.

## Keyed under the ticket

{{ <code path="examples/helpdesk/application/tickets.rs" anchor="attachment_key" /> }}

An `AttachmentName` is one path segment of `A-Z a-z 0-9 . _ -`, not starting with a dot
([chapter 1](@/tutorials/helpdesk/01-domain.md)), so no name reaches outside its
ticket's prefix. Attaching is a use case like the others: Cedar is asked about the
*ticket* (`ticket.attach`), so whoever may work a ticket may attach to it, and nobody
else:

{{ <code path="examples/helpdesk/application/tickets.rs" anchor="attach" /> }}

Reading an attachment asks `ticket.read`. There is no separate permission model for
files, and no URL that skips the ticket's.

## Served as a download

Whatever the uploader said the file is, the API answers it as a download, with the type
the uploader gave and `nosniff`, so a browser never renders an uploaded HTML file in the
API's origin:

{{ <code path="examples/helpdesk/adapter/inbound/rest.rs" anchor="download" /> }}

The adapter accepts JSON Patch, and an attachment has a `GET` and a `PUT`, but it is a
file, not JSON: its derived `PATCH` answers `415`. The example's test asserts each of
these.

## Configuration

The bucket comes from `objects.url`, set from the environment
(`JENNY__OBJECTS__URL=s3://helpdesk` with the standard `AWS_*` variables), and the bucket
itself is infrastructure, which jenny never creates:

{{ <code path="examples/helpdesk/config.yaml" anchor="objects" /> }}

Go deeper: [storage](@/features/storage.md),
[ADR-018](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-018-object-storage.md),
[ADR-014](https://github.com/sashakm/jenny/blob/main/docs/adr/ADR-014-json-patch-and-conditional-requests.md).
