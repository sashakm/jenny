//! The drop folder's use cases.

use std::sync::Arc;

use jenny::port::{Blob, BlobInfo};
use jenny::{Context, DomainError, DomainResult, use_cases};

use crate::domain::model::FileName;
use crate::domain::port::FileStore;

/// When an upload may be written: what an HTTP precondition asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Condition {
    /// Whatever is there (no precondition).
    Always,
    /// Only if there is no file of that name yet (`If-None-Match: *`).
    Absent,
    /// Only if there is a file of that name, whatever its content (`If-Match: *`).
    Present,
    /// Only if the file is still the one with this entity tag (`If-Match: "<tag>"`).
    Unchanged(String),
}

/// A file to put in the folder.
pub struct Upload {
    pub name: FileName,
    pub file: Blob,
    pub condition: Condition,
}

/// A file as written, and whether writing it made it.
pub struct Uploaded {
    pub info: BlobInfo,
    pub created: bool,
}

/// Everything the drop folder does.
#[derive(Clone)]
pub struct DropFolder {
    files: Arc<FileStore>,
}

#[use_cases]
impl DropFolder {
    pub fn new(files: Arc<FileStore>) -> Self {
        Self { files }
    }

    /// Put a file in the folder, if its condition holds.
    ///
    /// Each condition is the store's own conditional write, so it is decided with the
    /// write and no other writer can slip in between: `Absent` is `put_if_absent`,
    /// `Unchanged` is `put_if_match`. A condition that does not hold is
    /// [`Stale`](DomainError::Stale), a failed precondition (412), whatever the store
    /// called it.
    pub async fn upload(&self, upload: Upload, _cx: &Context) -> DomainResult<Uploaded> {
        let Upload {
            name,
            file,
            condition,
        } = upload;
        let key = name.as_str();
        match condition {
            Condition::Always => {
                // Only to answer 201 rather than 200: a writer in between changes the
                // status, never what is stored.
                let created = self.files.head(key).await?.is_none();
                let info = self.files.put(key, file).await?;
                Ok(Uploaded { info, created })
            }
            Condition::Absent => match self.files.put_if_absent(key, file).await {
                Ok(info) => Ok(Uploaded {
                    info,
                    created: true,
                }),
                Err(DomainError::Conflict { .. }) => Err(DomainError::stale(format!(
                    "there is a file `{name}` already"
                ))),
                Err(other) => Err(other),
            },
            Condition::Present => {
                // `*` matches whatever is there now: the tag read here, written against.
                // A write by someone else in between makes this a 412 although `*`
                // would have matched it; never an overwrite of a file that is gone.
                let current = self.files.head(key).await?.ok_or_else(|| {
                    DomainError::stale(format!("there is no file `{name}` to replace"))
                })?;
                let etag = current.etag.ok_or_else(|| {
                    DomainError::internal(format!("the store reports no entity tag for `{name}`"))
                })?;
                self.replace(key, file, &etag).await
            }
            Condition::Unchanged(etag) => self.replace(key, file, &etag).await,
        }
    }

    /// A file's bytes and content type, and what the store knows about it.
    pub async fn download(&self, name: FileName, _cx: &Context) -> DomainResult<(Blob, BlobInfo)> {
        self.files
            .get(name.as_str())
            .await?
            .ok_or_else(DomainError::not_found)
    }

    /// The files under the folder `under`, or every file; in name order.
    pub async fn list(
        &self,
        under: Option<FileName>,
        _cx: &Context,
    ) -> DomainResult<Vec<BlobInfo>> {
        let prefix = under.as_ref().map_or("", FileName::as_str);
        self.files.list(prefix).await
    }

    /// Take a file out of the folder. One that is not there is gone already, so a
    /// repeated delete succeeds.
    pub async fn delete(&self, name: FileName, _cx: &Context) -> DomainResult<()> {
        self.files.delete(name.as_str()).await
    }
}

impl DropFolder {
    async fn replace(&self, key: &str, file: Blob, etag: &str) -> DomainResult<Uploaded> {
        let info = self.files.put_if_match(key, file, etag).await?;
        Ok(Uploaded {
            info,
            created: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use jenny::memory::MemoryBlobs;

    use super::*;

    fn folder() -> DropFolder {
        DropFolder::new(Arc::new(MemoryBlobs::new()))
    }

    fn upload(name: &str, text: &str, condition: Condition) -> Upload {
        Upload {
            name: FileName::new(name).unwrap(),
            file: Blob::new(text.as_bytes().to_vec()).with_content_type("text/plain"),
            condition,
        }
    }

    #[tokio::test]
    async fn an_upload_says_whether_it_made_the_file() {
        let folder = folder();
        let cx = Context::new();
        let first = folder
            .upload(upload("a.txt", "1", Condition::Always), &cx)
            .await
            .unwrap();
        assert!(first.created);
        let again = folder
            .upload(upload("a.txt", "2", Condition::Always), &cx)
            .await
            .unwrap();
        assert!(!again.created);
        let (file, _) = folder
            .download(FileName::new("a.txt").unwrap(), &cx)
            .await
            .unwrap();
        assert_eq!(file.bytes().as_ref(), b"2");
        assert_eq!(file.content_type(), Some("text/plain"));
    }

    #[tokio::test]
    async fn a_condition_that_does_not_hold_is_stale_and_writes_nothing() {
        let folder = folder();
        let cx = Context::new();
        let made = folder
            .upload(upload("a.txt", "1", Condition::Absent), &cx)
            .await
            .unwrap();
        let etag = made.info.etag.unwrap();

        let exists = folder
            .upload(upload("a.txt", "2", Condition::Absent), &cx)
            .await;
        assert!(matches!(exists, Err(DomainError::Stale { .. })));
        let missing = folder
            .upload(upload("b.txt", "2", Condition::Present), &cx)
            .await;
        assert!(matches!(missing, Err(DomainError::Stale { .. })));

        folder
            .upload(
                upload("a.txt", "2", Condition::Unchanged(etag.clone())),
                &cx,
            )
            .await
            .unwrap();
        let stale = folder
            .upload(upload("a.txt", "3", Condition::Unchanged(etag)), &cx)
            .await;
        assert!(matches!(stale, Err(DomainError::Stale { .. })));
        folder
            .upload(upload("a.txt", "3", Condition::Present), &cx)
            .await
            .unwrap();
        let (file, _) = folder
            .download(FileName::new("a.txt").unwrap(), &cx)
            .await
            .unwrap();
        assert_eq!(file.bytes().as_ref(), b"3");
    }
}
