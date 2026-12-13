//! Bodies in every encoding the adapter speaks: [`Body`], negotiated by `Content-Type`
//! on the way in and `Accept` on the way out (ADR-021).

use std::ops::{Deref, DerefMut};

use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::header::{ACCEPT, CONTENT_TYPE, VARY};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::patch::PatchedPaths;
use crate::problem::Problem;

/// `application/json`, what every [`Body`] reads and writes.
pub const JSON_CONTENT_TYPE: &str = "application/json";

/// `application/protobuf`, what a [`Body`] also reads and writes with the `protobuf`
/// feature. `application/x-protobuf` is accepted as a synonym, in both headers.
pub const PROTOBUF_CONTENT_TYPE: &str = "application/protobuf";

/// A request or response body, in whichever encoding the client speaks.
///
/// As an extractor it reads the body by its `Content-Type`; as a response it writes the
/// encoding the request's `Accept` prefers. JSON always, through serde, and with the
/// `protobuf` feature also binary protobuf (`application/protobuf`), through the
/// `prost::Message` that `#[derive(Dto)]` emits. A handler does not change when the
/// feature is turned on:
///
/// ```
/// # use std::sync::Arc;
/// use jenny_rest::{ApiResult, Body, Ctx, StatusCode};
/// # use jenny_core::domain::DomainError;
/// # use jenny_core::port::Context;
/// # struct Notes;
/// # impl Notes { async fn create(&self, _: String, _: &Context) -> Result<String, DomainError> { Ok("1".into()) } }
/// // In a service, `String` is a DTO deriving `Dto`, `Deserialize` and `Serialize`.
/// async fn create(
///     notes: Arc<Notes>,
///     cx: Ctx,
///     Body(title): Body<String>,
/// ) -> ApiResult<(StatusCode, Body<String>)> {
///     Ok((StatusCode::CREATED, Body(notes.create(title, &cx).await?)))
/// }
/// ```
///
/// ### On the way in
///
/// | `Content-Type` | Read as | Failure |
/// |---|---|---|
/// | `application/json`, or any `application/…+json` | serde JSON | malformed: `400`, too large: `413` |
/// | `application/protobuf`, `application/x-protobuf` (feature `protobuf`) | `prost::Message::decode` | undecodable: `400`, too large: `413` |
/// | anything else, or none with a body | — | `415` |
///
/// A request with no `Content-Type` and no body is a `400`, as it was before there was
/// more than one encoding. The size limit is axum's `DefaultBodyLimit` for both. A body
/// a derived `PATCH` forwards to a `PUT` is always JSON, read so that a patch changing a
/// field the type ignores is refused with `422` (ADR-014). Nothing is validated here:
/// validation stays where it was, in the conversion into a command.
///
/// ### On the way out
///
/// The encoding is the one `Accept` gives the highest quality, JSON when there is no
/// `Accept`, for `*/*` and `application/*`, and whenever both are equally acceptable.
/// `application/protobuf` gets protobuf with the feature on. Negotiated responses carry
/// `Vary: Accept`. Nothing is validated on the way out.
///
/// An `Accept` that allows neither is `406`, as a [`Problem`] in JSON, ignoring the
/// `Accept` that asked for something else: a failure is always
/// `application/problem+json`, whatever the header says (401s and 503s from
/// authentication included). The `406` replaces whatever the handler wrapped the body
/// in, a `201` and its headers too. It applies to safe methods (`GET`, `HEAD`) only: a
/// `POST`, `PUT`, `PATCH` or `DELETE` has done its work by the time its body is encoded,
/// and a `406` then would tell the client it had not, so those answer JSON, which
/// RFC 9110 §12.5.1 allows (a server may disregard `Accept`).
///
/// Negotiation needs the request's `Accept`, which a response does not see; every route
/// of a [`Routes`](crate::Routes) group gets it from a layer the group installs. A `Body`
/// returned from a router of your own, outside a group, is always JSON.
///
/// ### The bound
///
/// A body type must be [`Wire`]: with `protobuf` that is `prost::Message + Default`,
/// which `#[derive(Dto)]` emits, and without it, anything. On top of that it needs
/// `DeserializeOwned` to be read and `Serialize` to be written. So a handler whose types
/// derive `Dto` compiles with and without the feature. A list or a bare scalar is not a
/// protobuf message: wrap it in a DTO (`NoteList { items }`, `Created { id }`), which
/// gRPC reuses too. Without `protobuf`, `Body<Vec<T>>` and `Body<Uuid>` still work, but
/// turning the feature on then means changing those handlers. With it, such a body fails
/// to compile on its root cause, ``the trait `prost::Message` is not implemented for
/// `Uuid` ``; as a handler's return type, axum reports only that the function is not a
/// `Handler`, and `#[axum::debug_handler]` names the body.
///
/// ### OpenAPI
///
/// jenny writes no OpenAPI paths: a service describes them with `utoipa::path`, whose
/// `request_body = T` and `body = T` mean JSON only. With `protobuf`, list both:
///
/// ```text
/// request_body(content((NoteRequest = "application/json"), (NoteRequest = "application/protobuf"))),
/// responses((status = 200, content((NoteResponse = "application/json"), (NoteResponse = "application/protobuf"))))
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Body<T>(pub T);

impl<T> Body<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for Body<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Body<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T> From<T> for Body<T> {
    fn from(value: T) -> Self {
        Self(value)
    }
}

/// What a [`Body`] can carry beyond serde: with the `protobuf` feature, a protobuf
/// message (`prost::Message + Default`, which `#[derive(Dto)]` emits); without it,
/// anything.
///
/// Implemented for every type that qualifies, never by hand. It exists so that a
/// handler's signature is the same with and without the feature.
#[cfg(not(feature = "protobuf"))]
pub trait Wire {}

#[cfg(not(feature = "protobuf"))]
impl<T: ?Sized> Wire for T {}

/// What a [`Body`] can carry beyond serde: with the `protobuf` feature, a protobuf
/// message (`prost::Message + Default`, which `#[derive(Dto)]` emits); without it,
/// anything.
///
/// Implemented for every type that qualifies, never by hand. It exists so that a
/// handler's signature is the same with and without the feature.
///
/// A type that is not a message fails to compile naming the root cause, prost's
/// `Message`, since the compiler reports the blanket impl's unmet bound rather than this
/// trait: derive `jenny::Dto` with `#[dto(tag = n)]` on every field, and wrap a list or a
/// scalar in a DTO.
#[cfg(feature = "protobuf")]
pub trait Wire: jenny_core::proto::Message + Default {}

#[cfg(feature = "protobuf")]
impl<T: jenny_core::proto::Message + Default> Wire for T {}

/// The encodings a body can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Json,
    #[cfg(feature = "protobuf")]
    Protobuf,
}

/// What a request's `Content-Type` says about its body.
enum Declared {
    Json,
    Protobuf,
    Missing,
    Other,
}

fn declared(headers: &HeaderMap) -> Declared {
    let Some(value) = headers.get(CONTENT_TYPE) else {
        return Declared::Missing;
    };
    let Some((kind, subtype)) = value.to_str().ok().and_then(media_type) else {
        return Declared::Other;
    };
    match (kind.as_str(), subtype.as_str()) {
        ("application", "json") => Declared::Json,
        ("application", sub) if sub.ends_with("+json") => Declared::Json,
        ("application", "protobuf" | "x-protobuf") => Declared::Protobuf,
        _ => Declared::Other,
    }
}

/// The lower-cased `type` and `subtype` of a media type, parameters dropped.
fn media_type(text: &str) -> Option<(String, String)> {
    let essence = text.split(';').next()?.trim();
    let (kind, subtype) = essence.split_once('/')?;
    let (kind, subtype) = (kind.trim(), subtype.trim());
    if kind.is_empty() || subtype.is_empty() {
        return None;
    }
    Some((kind.to_ascii_lowercase(), subtype.to_ascii_lowercase()))
}

fn unsupported_media_type() -> Problem {
    #[cfg(feature = "protobuf")]
    let accepted = format!("`{JSON_CONTENT_TYPE}` or `{PROTOBUF_CONTENT_TYPE}`");
    #[cfg(not(feature = "protobuf"))]
    let accepted = format!("`{JSON_CONTENT_TYPE}`");
    Problem::unsupported_media_type(format!("this resource reads {accepted} bodies"))
}

impl<T, S> FromRequest<S> for Body<T>
where
    T: DeserializeOwned + Wire,
    S: Send + Sync,
{
    type Rejection = Problem;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        if let Some(patched) = req.extensions().get::<PatchedPaths>().cloned() {
            return from_patched(req, state, patched).await.map(Body);
        }
        match declared(req.headers()) {
            // The bytes as `axum::Json` reads them, with its reasons as problems, but
            // without its own `Content-Type` check: `declared` has decided, and the
            // `mime` parser behind that check refuses what RFC 9110 allows, such as
            // whitespace before the parameters (#252).
            Declared::Json => {
                let bytes = read(req, state).await?;
                match axum::Json::<T>::from_bytes(&bytes) {
                    Ok(axum::Json(value)) => Ok(Body(value)),
                    Err(rejection) => Err(body_problem(rejection.status(), rejection.body_text())),
                }
            }
            #[cfg(feature = "protobuf")]
            Declared::Protobuf => {
                let bytes = read(req, state).await?;
                T::decode(bytes).map(Body).map_err(|e| {
                    Problem::invalid(format!(
                        "Failed to decode the protobuf body into the target type: {e}"
                    ))
                })
            }
            #[cfg(not(feature = "protobuf"))]
            Declared::Protobuf => Err(unsupported_media_type()),
            Declared::Missing => {
                // Nothing to read and nothing declared is the malformed request it
                // always was; a body of unknown type is one this resource cannot read.
                if read(req, state).await?.is_empty() {
                    Err(Problem::invalid(
                        "Expected request with `Content-Type: application/json`",
                    ))
                } else {
                    Err(unsupported_media_type())
                }
            }
            Declared::Other => Err(unsupported_media_type()),
        }
    }
}

/// The whole body, within `DefaultBodyLimit`.
async fn read<S: Send + Sync>(req: Request, state: &S) -> Result<Bytes, Problem> {
    Bytes::from_request(req, state)
        .await
        .map_err(|rejection| body_problem(rejection.status(), rejection.body_text()))
}

/// A body sent on by a derived `PATCH` (see [`crate::patch`]): the patched JSON
/// representation, which may carry fields this type does not take. Those are ignored as
/// usual — unless the patch is what changed them, which would otherwise succeed without
/// effect.
///
/// The ignored fields are collected from the representation before the patch as well as
/// after it: a field the patch removed is only in the one before.
async fn from_patched<T, S>(req: Request, state: &S, patched: PatchedPaths) -> Result<T, Problem>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    let bytes = read(req, state).await?;
    patched.mark_checked();

    let mut ignored = Vec::new();
    // The value is not wanted, only what it ignored, so `T` is built twice per patch
    // (a `Deserialize` with side effects runs twice). A representation this type
    // cannot read (one the patch is about to complete) reports only the fields it
    // ignored before the first error, in the map's key order; ignored keys after it go
    // unseen there. The body after the patch is the one that must read.
    let _ = serde_ignored::deserialize::<_, _, T>(patched.before(), |path| {
        ignored.push(crate::patch::pointer(&path))
    });
    let value: T =
        serde_ignored::deserialize(&mut serde_json::Deserializer::from_slice(&bytes), |path| {
            ignored.push(crate::patch::pointer(&path))
        })
        .map_err(|e| {
            Problem::invalid(format!(
                "Failed to deserialize the JSON body into the target type: {e}"
            ))
        })?;

    match ignored.iter().find_map(|path| patched.changed_within(path)) {
        Some(changed) => Err(Problem::unprocessable(format!(
            "`{changed}` cannot be changed through this resource"
        ))),
        None => Ok(value),
    }
}

pub(crate) fn body_problem(status: StatusCode, text: String) -> Problem {
    // A body too large is a distinct failure and deserves its own status.
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        Problem::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "urn:jenny:problem:payload-too-large",
            "Payload Too Large",
        )
        .with_detail(text)
    } else {
        Problem::invalid(text)
    }
}

impl<T> IntoResponse for Body<T>
where
    T: Serialize + Wire,
{
    fn into_response(self) -> Response {
        // Outside a `Routes` group nobody told us what was asked for: JSON, as always.
        let Ok(encoding) = ACCEPTED.try_with(|accepted| {
            preferred(&accepted.values).or(accepted.lenient.then_some(Encoding::Json))
        }) else {
            return axum::Json(self.0).into_response();
        };
        let mut response = match encoding {
            Some(Encoding::Json) => axum::Json(self.0).into_response(),
            #[cfg(feature = "protobuf")]
            Some(Encoding::Protobuf) => (
                [(
                    CONTENT_TYPE,
                    HeaderValue::from_static(PROTOBUF_CONTENT_TYPE),
                )],
                self.0.encode_to_vec(),
            )
                .into_response(),
            None => {
                // `negotiate` replaces this response whole, so that a status or headers
                // the handler wrapped around the body cannot dress up the refusal.
                let mut response = not_acceptable().into_response();
                response.extensions_mut().insert(NotAcceptable);
                response
            }
        };
        response
            .headers_mut()
            .append(VARY, HeaderValue::from_static("accept"));
        response
    }
}

/// Marks the response of a [`Body`] that `Accept` allowed in no encoding.
#[derive(Clone, Copy, Debug)]
struct NotAcceptable;

fn not_acceptable() -> Problem {
    #[cfg(feature = "protobuf")]
    let offered = format!("`{JSON_CONTENT_TYPE}` and `{PROTOBUF_CONTENT_TYPE}`");
    #[cfg(not(feature = "protobuf"))]
    let offered = format!("`{JSON_CONTENT_TYPE}`");
    Problem::from_status(StatusCode::NOT_ACCEPTABLE).with_detail(format!(
        "`Accept` allows none of what this resource sends: {offered}"
    ))
}

/// The `Accept` values of the request being served.
#[derive(Clone, Debug, Default)]
pub(crate) struct Accepted {
    values: Vec<HeaderValue>,
    /// The method is not safe, so its effects have happened by the time the body is
    /// encoded: answer JSON rather than `406`.
    lenient: bool,
}

impl Accepted {
    /// What a derived `PATCH` asks of the `GET` it reads: JSON, whatever the client
    /// accepts, since a JSON Patch applies to JSON.
    pub(crate) fn json() -> Self {
        Self {
            values: vec![HeaderValue::from_static(JSON_CONTENT_TYPE)],
            lenient: false,
        }
    }

    /// Run `future` with these as the values a [`Body`] response negotiates against.
    pub(crate) async fn scope<F: Future>(self, future: F) -> F::Output {
        ACCEPTED.scope(self, future).await
    }
}

tokio::task_local! {
    static ACCEPTED: Accepted;
}

/// The layer every [`Routes`](crate::Routes) group installs: the request's `Accept`,
/// for the [`Body`] its handler returns.
pub(crate) async fn negotiate(request: Request, next: Next) -> Response {
    let accepted = Accepted {
        values: request.headers().get_all(ACCEPT).iter().cloned().collect(),
        lenient: !request.method().is_safe(),
    };
    let response = accepted.scope(next.run(request)).await;
    if response.extensions().get::<NotAcceptable>().is_none() {
        return response;
    }
    let mut refused = not_acceptable().into_response();
    refused
        .headers_mut()
        .insert(VARY, HeaderValue::from_static("accept"));
    refused
}

/// One media range of an `Accept` header.
struct Range {
    kind: String,
    subtype: String,
    /// The quality, in thousandths.
    quality: u16,
}

/// The encoding `Accept` prefers; `None` when it allows none of them.
fn preferred(values: &[HeaderValue]) -> Option<Encoding> {
    let ranges: Vec<Range> = values
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|text| text.split(','))
        .filter_map(range)
        .collect();
    if ranges.is_empty() {
        // No `Accept`, or nothing in it: anything goes (RFC 9110 §12.5.1).
        return Some(Encoding::Json);
    }

    let json = quality(&ranges, &["json"]);
    #[cfg(feature = "protobuf")]
    {
        let protobuf = quality(&ranges, &["protobuf", "x-protobuf"]);
        if protobuf > json {
            return Some(Encoding::Protobuf);
        }
    }
    (json > 0).then_some(Encoding::Json)
}

/// `type/subtype;q=0.5`, with parameters other than `q` ignored. A range that does not
/// parse is left out.
fn range(text: &str) -> Option<Range> {
    let mut parts = text.split(';');
    let (kind, subtype) = media_type(parts.next()?)?;
    let mut quality = 1000;
    for parameter in parts {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("q") {
            quality = parse_quality(value.trim())?;
        }
    }
    Some(Range {
        kind,
        subtype,
        quality,
    })
}

/// RFC 9110's `qvalue`: `0`, `1` or a decimal between with at most three places.
fn parse_quality(text: &str) -> Option<u16> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let thousandths: u16 = format!("{fraction:0<3}").parse().ok()?;
    match whole {
        "0" => Some(thousandths),
        "1" if thousandths == 0 => Some(1000),
        _ => None,
    }
}

/// The quality `application/<one of subtypes>` gets: that of the most specific range
/// matching it, the highest one where several are as specific.
fn quality(ranges: &[Range], subtypes: &[&str]) -> u16 {
    ranges
        .iter()
        .filter_map(|range| {
            let specificity = match (range.kind.as_str(), range.subtype.as_str()) {
                ("application", sub) if subtypes.contains(&sub) => 3,
                ("application", "*") => 2,
                ("*", "*") => 1,
                _ => return None,
            };
            Some((specificity, range.quality))
        })
        .max()
        .map_or(0, |(_, quality)| quality)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefers(accept: &[&str]) -> Option<Encoding> {
        let values: Vec<HeaderValue> = accept
            .iter()
            .map(|v| HeaderValue::from_str(v).unwrap())
            .collect();
        preferred(&values)
    }

    #[test]
    fn json_is_the_answer_to_no_preference() {
        for accept in [
            &[][..],
            &[""],
            &["*/*"],
            &["application/*"],
            &["application/json"],
            &["Application/JSON; charset=utf-8"],
            &["text/html, */*;q=0.1"],
        ] {
            assert_eq!(prefers(accept), Some(Encoding::Json), "{accept:?}");
        }
    }

    #[test]
    fn nothing_acceptable_is_none() {
        for accept in [
            &["text/html"][..],
            &["application/json;q=0"],
            &["*/*;q=0"],
            &["application/xml, text/*"],
        ] {
            assert_eq!(prefers(accept), None, "{accept:?}");
        }
    }

    #[test]
    fn the_most_specific_range_decides() {
        // `application/json;q=0` excludes JSON although `*/*` would allow it.
        assert_eq!(prefers(&["*/*, application/json;q=0"]), {
            #[cfg(feature = "protobuf")]
            {
                Some(Encoding::Protobuf)
            }
            #[cfg(not(feature = "protobuf"))]
            {
                None
            }
        });
    }

    #[test]
    fn qualities_parse_as_rfc_9110_writes_them() {
        assert_eq!(parse_quality("1"), Some(1000));
        assert_eq!(parse_quality("1.000"), Some(1000));
        assert_eq!(parse_quality("0.5"), Some(500));
        assert_eq!(parse_quality("0.05"), Some(50));
        assert_eq!(parse_quality("0"), Some(0));
        for bad in ["1.5", "2", "0.1234", "-1", "x", "0.x"] {
            assert_eq!(parse_quality(bad), None, "{bad}");
        }
        // A range whose quality does not parse is left out.
        assert_eq!(prefers(&["application/json;q=high"]), Some(Encoding::Json));
    }

    #[cfg(feature = "protobuf")]
    #[test]
    fn protobuf_wins_only_when_preferred() {
        assert_eq!(prefers(&["application/protobuf"]), Some(Encoding::Protobuf));
        assert_eq!(
            prefers(&["application/x-protobuf"]),
            Some(Encoding::Protobuf)
        );
        assert_eq!(
            prefers(&["application/json;q=0.5, application/protobuf"]),
            Some(Encoding::Protobuf)
        );
        assert_eq!(
            prefers(&["application/protobuf;q=0.5, application/json"]),
            Some(Encoding::Json)
        );
        // Equal: JSON.
        assert_eq!(
            prefers(&["application/protobuf, application/json"]),
            Some(Encoding::Json)
        );
        assert_eq!(
            prefers(&["application/protobuf;q=0.8", "application/json;q=0.8"]),
            Some(Encoding::Json)
        );
    }

    #[cfg(not(feature = "protobuf"))]
    #[test]
    fn protobuf_alone_is_not_acceptable_without_the_feature() {
        assert_eq!(prefers(&["application/protobuf"]), None);
    }
}
