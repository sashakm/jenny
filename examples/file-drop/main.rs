//! A shared drop folder: files put in, listed, fetched and taken out, kept in an S3 bucket.
//!
//! What it shows, how to run it and how it is tested: `examples/file-drop/README.md`.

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
