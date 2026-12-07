//! A shared drop folder: files put in, listed, fetched and taken out, kept in an S3
//! bucket.
//!
//! ```text
//! domain/            a file's name, the folder's one rule, and the port files go through
//! application/       the use cases: upload (with its condition), download, list, delete
//! adapter/
//!   inbound/rest     HTTP in, and HTTP's preconditions mapped onto conditional writes
//! main.rs            the composition root
//! ```
//!
//! A file is bytes, not an aggregate, so it goes through the [`Blobs`](jenny::port::Blobs)
//! port rather than a `Store` (ADR-018): written whole, read whole, listed under a path.
//! [`ObjectBlobs`](jenny::objects::ObjectBlobs) answers it over S3 and everything that
//! speaks it (MinIO, Garage, SeaweedFS, Ceph RGW, R2, RustFS). Nothing falls back to
//! memory: without `objects.url` the service does not start.
//!
//! **Conditional writes are turned on in `config.yaml`.** Two people dropping a file
//! of the same name must not silently overwrite each other, so an upload can ask to be
//! written only if no such file exists (`If-None-Match: *`), or only if the file is
//! still the one it read (`If-Match`). The store decides both with the write. But
//! jenny turns them off for S3 until a service says otherwise: a server that ignored
//! the headers would overwrite, and nothing on this side could tell. So `config.yaml`
//! sets `objects.options.conditional_put: etag`, for a server that honours them, as AWS
//! S3 and the servers jenny is tested against do. Without it, a conditional upload is
//! refused with a 500 rather than written unconditionally.
//!
//! **S3 only.** A directory (`JENNY__OBJECTS__URL=file:///tmp/drop`) cannot run this
//! example: `object_store` keeps no content type there, so every upload that sends one
//! is refused (500), and it cannot do `If-Match`. Memory (`memory://`) can, but forgets
//! everything on restart.
//!
//! Run it against a local S3-compatible server (any bucket the keys can write):
//!
//! ```sh
//! docker run -d --rm -p 9000:9000 -e RUSTFS_ACCESS_KEY=drop -e RUSTFS_SECRET_KEY=drop-secret \
//!   rustfs/rustfs:1.0.6
//! curl --aws-sigv4 aws:amz:us-east-1:s3 --user drop:drop-secret -X PUT localhost:9000/drop
//! JENNY__OBJECTS__URL=s3://drop/folder \
//!   AWS_ENDPOINT=http://localhost:9000 AWS_ALLOW_HTTP=true AWS_REGION=us-east-1 \
//!   AWS_ACCESS_KEY_ID=drop AWS_SECRET_ACCESS_KEY=drop-secret \
//!   cargo run --example file-drop --features server,objects -- \
//!   --config-path examples/file-drop/config.yaml
//! ```
//!
//! On AWS, `JENNY__OBJECTS__URL=s3://<bucket>/<prefix>` is enough: the credentials come
//! from the role, as the AWS SDKs find them. Then:
//!
//! ```sh
//! curl -i -X PUT localhost:8000/api/files/2026/q4/report.txt -H 'content-type: text/plain' \
//!   -H 'if-none-match: *' --data-binary 'first draft'      # 201, ETag: "…"
//! curl -X PUT localhost:8000/api/files/2026/q4/report.txt -H 'if-none-match: *' \
//!   --data-binary 'mine!'                                   # 412: there is one already
//! curl -i localhost:8000/api/files/2026/q4/report.txt        # text/plain, ETag: "…"
//! curl -X PUT localhost:8000/api/files/2026/q4/report.txt -H 'content-type: text/plain' \
//!   -H 'if-match: "<that tag>"' --data-binary 'second draft' # 200; again with it: 412
//! curl 'localhost:8000/api/files?prefix=2026'
//! curl -X DELETE localhost:8000/api/files/2026/q4/report.txt # 204
//! ```

mod adapter;
mod application;
mod domain;

#[cfg(test)]
mod example_test;

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jenny::rest::RestAdapter;
use jenny::server::JennyServer;

use application::files::DropFolder;
use domain::port::FileStore;

/// Wire the service together: driven adapters, use cases, driving adapters.
fn build(mut server: JennyServer) -> Result<JennyServer> {
    // --- driven adapters: the bucket ---------------------------------------------
    // Configured from `objects` (the URL, the options, and the `AWS_*` variables
    // beneath them), and reported by readiness.
    let files: Arc<FileStore> = server.objects()?.context(
        "this example keeps its files in an object store: set objects.url, best as \
         JENNY__OBJECTS__URL=s3://<bucket>[/<prefix>]",
    )?;

    // --- application -------------------------------------------------------------
    let folder = DropFolder::new(files);

    // --- driving adapters: HTTP --------------------------------------------------
    let rest = RestAdapter::new("file-drop")?
        .describe("A shared drop folder in an S3 bucket")
        .mount(adapter::inbound::rest::files(folder))?;

    server.register(rest)
}

#[tokio::main]
async fn main() -> Result<()> {
    build(JennyServer::from_args(jenny::service!())?)?
        .run()
        .await
}
