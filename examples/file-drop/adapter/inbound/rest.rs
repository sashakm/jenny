//! HTTP in: files as they come, their preconditions, and the status codes.
//!
//! A file is not JSON: `PUT /files/{name}` stores the request's body and `content-type`
//! as they are, and `GET` answers them back with the store's entity tag as `ETag`. A
//! name may hold `/` (`2026/q4/report.pdf`), so the route takes the rest of the path.
//!
//! The preconditions are HTTP's, mapped onto the store's conditional writes:
//!
//! | Request | Written |
//! |---|---|
//! | no precondition | always, 201 when new and 200 when replaced |
//! | `If-None-Match: *` | only when there is no such file (`put_if_absent`) |
//! | `If-Match: "<tag>"` | only when the file still has that tag (`put_if_match`) |
//! | `If-Match: *` | only when there is such a file (its tag read, then `put_if_match`: a write in between is a 412 too) |
//! | both headers | never: 400 |
//!
//! One that does not hold is `412 Precondition Failed`, as problem JSON, and so is one
//! this adapter cannot check with the write (a weak tag, a list of several,
//! `If-None-Match` with a tag): refusing is the safe answer, ignoring it would let the
//! write through.
//!
//! **Serving what anyone uploaded.** A file comes back with the content type its
//! uploader chose, from the API's own origin, so an HTML or SVG file with a script in it
//! would run in the browser of whoever opened its link. `GET` therefore answers with
//! `Content-Disposition: attachment` (a download, never a page) and
//! `X-Content-Type-Options: nosniff`. A real service also authenticates uploads, and
//! serves downloads from an origin of their own (or a signed URL to the bucket).
//!
//! The entity tag is the store's own, passed through as S3 gives it (quoted). It is
//! *not* the `Version` that `Versioned` and `IfMatch` use for aggregates, so this
//! adapter reads the two headers itself.
//!
//! A request body is at most 2 MiB, axum's default: uploads are read whole, as the
//! `Blobs` port writes them (streaming and multipart are *Not built yet*, ADR-018).

use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use jenny::Dto;
use jenny::port::{Blob, BlobInfo};
use jenny::rest::header::{
    CONTENT_DISPOSITION, CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, X_CONTENT_TYPE_OPTIONS,
};
use jenny::rest::{
    ApiResult, Body, Ctx, HeaderMap, HeaderValue, Path, Problem, Query, Routes, StatusCode,
};
use serde::{Deserialize, Serialize};

use crate::application::files::{Condition, DropFolder, Upload};
use crate::domain::model::FileName;

/// What a listing says about each file.
#[derive(Debug, Default, Serialize, Dto)]
pub struct FileResponse {
    #[dto(tag = 1)]
    name: String,
    /// In bytes.
    #[dto(tag = 2)]
    // `protobuf` (on in every `--all-features` build of the workspace) wants a 64-bit
    // field to say how proto3 JSON reads it; it still writes a number, so the JSON is
    // the same with or without it. Not a choice of backend: the example has one.
    #[cfg_attr(feature = "protobuf", serde(with = "jenny::proto::json::int64"))]
    size: u64,
    /// The `ETag` a `GET` answers with, for an `If-Match`.
    #[dto(tag = 3)]
    etag: Option<String>,
    #[dto(tag = 4)]
    modified: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Dto)]
pub struct FileList {
    #[dto(tag = 1)]
    items: Vec<FileResponse>,
}

/// `?prefix=2026/q4`: the files in that folder and below it.
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    prefix: Option<String>,
}

impl From<BlobInfo> for FileResponse {
    fn from(info: BlobInfo) -> Self {
        Self {
            etag: info.etag.as_deref().map(entity_tag),
            name: info.key,
            size: info.size,
            modified: info.modified,
        }
    }
}

/// The store's tag as an HTTP entity tag: S3's come quoted already, others are quoted
/// here.
fn entity_tag(tag: &str) -> String {
    if tag.starts_with('"') || tag.starts_with("W/\"") {
        tag.to_string()
    } else {
        format!("\"{tag}\"")
    }
}

/// The one value a precondition header has, if it is there at all.
fn single(
    headers: &HeaderMap,
    name: &jenny::rest::header::HeaderName,
) -> ApiResult<Option<String>> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .map_err(|_| Problem::invalid(format!("`{name}` is not valid text")))?
        .trim();
    if values.next().is_some() {
        return Err(Problem::precondition_failed(format!(
            "`{name}` lists several entity tags; this resource checks one at a time"
        )));
    }
    Ok(Some(text.to_string()))
}

/// One strong entity tag: `"…"`, with no `"` inside. A comma inside is allowed (RFC 9110
/// `etagc`); a list (`"a", "b"`) has more quotes, and a weak tag starts with `W/`.
fn is_strong_tag(text: &str) -> bool {
    text.len() >= 2
        && text.starts_with('"')
        && text.ends_with('"')
        && !text[1..text.len() - 1].contains('"')
}

/// What the request's `If-Match` / `If-None-Match` ask of the write.
fn condition(headers: &HeaderMap) -> ApiResult<Condition> {
    match (
        single(headers, &IF_MATCH)?,
        single(headers, &IF_NONE_MATCH)?,
    ) {
        (None, None) => Ok(Condition::Always),
        (Some(_), Some(_)) => Err(Problem::invalid(
            "send `If-Match` or `If-None-Match`, not both",
        )),
        (None, Some(none_match)) if none_match == "*" => Ok(Condition::Absent),
        (None, Some(none_match)) => Err(Problem::precondition_failed(format!(
            "`If-None-Match: {none_match}` cannot be checked on a write: only `*` (no such \
             file yet) can"
        ))),
        (Some(matching), None) if matching == "*" => Ok(Condition::Present),
        (Some(matching), None) if is_strong_tag(&matching) => Ok(Condition::Unchanged(matching)),
        (Some(matching), None) => Err(Problem::precondition_failed(format!(
            "`If-Match: {matching}` can never match: only one strong entity tag, as `ETag` \
             gives it, or `*`"
        ))),
    }
}

async fn list(
    State(folder): State<DropFolder>,
    Query(query): Query<ListQuery>,
    cx: Ctx,
) -> ApiResult<Body<FileList>> {
    let under = query
        .prefix
        .map(|prefix| prefix.trim_matches('/').to_string())
        .filter(|prefix| !prefix.is_empty())
        .map(FileName::new)
        .transpose()?;
    let found = folder.list(under, &cx).await?;
    Ok(Body(FileList {
        items: found.into_iter().map(FileResponse::from).collect(),
    }))
}

/// The body as it came, with its media type: a file is whatever the client sent.
async fn upload(
    State(folder): State<DropFolder>,
    Path(name): Path<String>,
    headers: HeaderMap,
    cx: Ctx,
    body: Bytes,
) -> ApiResult<Response> {
    let name = FileName::new(name)?;
    let condition = condition(&headers)?;
    let mut file = Blob::new(body);
    if let Some(media) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        file = file.with_content_type(media);
    }
    let uploaded = folder
        .upload(
            Upload {
                name,
                file,
                condition,
            },
            &cx,
        )
        .await?;
    let status = if uploaded.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let etag = tag_header(&uploaded.info);
    let mut response = (status, Body(FileResponse::from(uploaded.info))).into_response();
    if let Some(etag) = etag {
        response.headers_mut().insert(ETAG, etag);
    }
    Ok(response)
}

/// A file's entity tag as an `ETag` header value, when the store reported one.
fn tag_header(info: &BlobInfo) -> Option<HeaderValue> {
    let tag = entity_tag(info.etag.as_deref()?);
    HeaderValue::from_str(&tag).ok()
}

async fn download(
    State(folder): State<DropFolder>,
    Path(name): Path<String>,
    cx: Ctx,
) -> ApiResult<Response> {
    let (file, info) = folder.download(FileName::new(name)?, &cx).await?;
    let media = file
        .content_type()
        .unwrap_or("application/octet-stream")
        .to_string();
    let mut response = (
        [
            (CONTENT_TYPE, media),
            // A download, never a page of the API's origin: see the module doc.
            (CONTENT_DISPOSITION, "attachment".to_string()),
            (X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        file.into_bytes(),
    )
        .into_response();
    if let Some(etag) = tag_header(&info) {
        response.headers_mut().insert(ETAG, etag);
    }
    Ok(response)
}

async fn delete(
    State(folder): State<DropFolder>,
    Path(name): Path<String>,
    cx: Ctx,
) -> ApiResult<StatusCode> {
    folder.delete(FileName::new(name)?, &cx).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /files?prefix=…`, and `PUT`, `GET`, `DELETE` on `/files/{name}`.
pub fn files(folder: DropFolder) -> Routes {
    Routes::new("files")
        .describe("A shared drop folder: put files in, list them, take them out")
        .get("/files", list)
        .put("/files/{*name}", upload)
        .get("/files/{*name}", download)
        .delete("/files/{*name}", delete)
        .with_state(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(name: &'static str, value: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(name, HeaderValue::from_static(value));
        headers
    }

    #[test]
    fn preconditions_map_onto_conditions() {
        assert_eq!(condition(&HeaderMap::new()).unwrap(), Condition::Always);
        assert_eq!(
            condition(&with("if-none-match", "*")).unwrap(),
            Condition::Absent
        );
        assert_eq!(
            condition(&with("if-match", "*")).unwrap(),
            Condition::Present
        );
        assert_eq!(
            condition(&with("if-match", "\"a,b\"")).unwrap(),
            Condition::Unchanged("\"a,b\"".to_string()),
            "a comma inside one tag"
        );
    }

    #[test]
    fn a_precondition_that_cannot_be_checked_is_refused() {
        for (name, value) in [
            ("if-match", "\""),
            ("if-match", "W/\"a\""),
            ("if-match", "\"a\", \"b\""),
            ("if-match", "a"),
            ("if-none-match", "\"a\""),
        ] {
            let refused = condition(&with(name, value)).unwrap_err();
            assert_eq!(refused.status(), StatusCode::PRECONDITION_FAILED, "{value}");
        }
        let mut both = with("if-match", "*");
        both.insert("if-none-match", HeaderValue::from_static("*"));
        assert_eq!(
            condition(&both).unwrap_err().status(),
            StatusCode::BAD_REQUEST
        );
    }
}
