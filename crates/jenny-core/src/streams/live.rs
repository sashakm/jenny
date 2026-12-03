//! The live resource (ADR-022, decision 11): one resource's `<kind>.updated` patches,
//! from the version a client read on, as a [`LiveResource`] declares it and
//! [`LiveVersions`] orders them. No protocol in here: `jenny-rest` serves it as SSE
//! (`Routes::changes`), and `jenny-grpc` as a server-streaming method
//! (`GrpcRoutes::live`).

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use serde::Deserialize;

use crate::domain::{Aggregate, DomainError, DomainResult};
use crate::port::outbound::Resource;
use crate::port::{Context, EventFeed, Feed, FeedFilter, FeedItem, FeedRequest, Version};

/// Reads a live resource by the id its request names: its current version, and the
/// Cedar resource the `subscribe` check asks about. See [`LiveResource::of`].
pub type VersionedReader = Arc<
    dyn Fn(
            String,
            Context,
        ) -> Pin<Box<dyn Future<Output = DomainResult<(Version, Resource)>> + Send>>
        + Send
        + Sync,
>;

/// A live resource as a service declares it: the aggregate `A` whose
/// `<A::KIND>.updated` patches it carries, the path parameter naming the resource, the
/// read that opens it, and the feed to follow.
///
/// ```
/// use std::sync::Arc;
/// use jenny_core::domain::{Aggregate, DomainError};
/// use jenny_core::memory::MemoryFeed;
/// use jenny_core::port::Version;
/// use jenny_core::port::outbound::Resource;
/// use jenny_core::streams::LiveResource;
/// # #[derive(serde::Serialize, serde::Deserialize)]
/// # struct Note { id: String }
/// # impl Aggregate for Note {
/// #     type Id = String;
/// #     const KIND: &'static str = "note";
/// #     fn id(&self) -> String { self.id.clone() }
/// # }
///
/// let notes = LiveResource::<Note>::of("id", |id, _cx| async move {
///     // Usually the use case's read: authorized, and a missing note is `NotFound`.
///     let resource = Resource::new("Note", id).within(Resource::new("Scope", "acme"));
///     Ok((Version::new(3), resource))
/// })
/// .feed(Arc::new(MemoryFeed::new()));
/// assert_eq!(notes.event(), "note.updated");
/// assert!(notes.validate().is_ok());
/// ```
pub struct LiveResource<A> {
    param: String,
    read: VersionedReader,
    feed: Option<Arc<dyn EventFeed>>,
    aggregate: PhantomData<fn() -> A>,
}

impl<A: Aggregate> LiveResource<A> {
    /// The resource whose id is the request's `param`, opened by `read`.
    ///
    /// `read` returns the resource's current [`Version`] and the Cedar [`Resource`]
    /// [`authorize_subscription`](super::authorize_subscription) asks about, with its
    /// parents (the scopes it is in): usually through the use case's read, so reading is
    /// authorized too, and a [`NotFound`](DomainError::NotFound) answers `404`. An id
    /// that does not parse as an `A::Id` is `NotFound` too. The resource's
    /// [`id`](Resource::id) must be the one the `<kind>.updated` events carry, which is
    /// `A::id`'s `Display` form: another is an internal error, since the stream would
    /// follow nothing.
    ///
    /// It runs twice when a stream opens: once to authorize it, and once after the feed
    /// is subscribed, for the version the stream starts from, so that no change made in
    /// between is lost.
    ///
    /// Versions are per id: a resource removed and created again under the same id
    /// starts over at 1, and a stream left open across that cannot tell its patches
    /// from the old ones. Ids that are never reused (such as UUIDs) avoid it.
    pub fn of<F, Fut>(param: impl Into<String>, read: F) -> Self
    where
        A::Id: FromStr,
        F: Fn(A::Id, Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = DomainResult<(Version, Resource)>> + Send + 'static,
    {
        let read = Arc::new(read);
        let read: VersionedReader = Arc::new(move |id: String, cx| {
            let read = read.clone();
            Box::pin(async move {
                let parsed = id.parse::<A::Id>().map_err(|_| DomainError::not_found())?;
                let expected = parsed.to_string();
                let (version, resource) = read(parsed, cx).await?;
                // The feed is filtered by this id: another would stream nothing, silently.
                if resource.id() != expected {
                    return Err(DomainError::internal(format!(
                        "a live {}'s read returned the resource `{}`, not `{expected}`, \
                         the id its events carry",
                        A::KIND,
                        resource.id()
                    )));
                }
                Ok((version, resource))
            })
        });
        Self {
            param: param.into(),
            read,
            feed: None,
            aggregate: PhantomData,
        }
    }

    /// Where the patches come from: `JennyServer::feed()`, or a `MemoryFeed` in tests.
    pub fn feed(mut self, feed: Arc<dyn EventFeed>) -> Self {
        self.feed = Some(feed);
        self
    }

    /// The one kind this stream follows: `<A::KIND>.updated`.
    pub fn event(&self) -> String {
        format!("{}.updated", A::KIND)
    }

    /// The path parameter naming the resource.
    pub fn param(&self) -> &str {
        &self.param
    }

    /// [`Invalid`](DomainError::Invalid) for a live resource that cannot be served: a
    /// blank parameter, or no feed.
    pub fn validate(&self) -> DomainResult<()> {
        if self.param.trim().is_empty() {
            return Err(DomainError::invalid(
                "a live resource needs the path parameter naming its resource",
            ));
        }
        if self.feed.is_none() {
            return Err(DomainError::invalid(
                "a live resource needs a feed: .feed(server.feed()?)",
            ));
        }
        Ok(())
    }

    /// The resource `id` names, as the read sees it with `cx`.
    pub async fn read(&self, id: &str, cx: Context) -> DomainResult<(Version, Resource)> {
        (self.read)(id.to_string(), cx).await
    }

    /// Subscribe to `resource`'s patches. Only after the stream was
    /// [authorized](super::authorize_subscription) and given a
    /// [`StreamSlot`](super::StreamSlot).
    pub async fn subscribe(&self, resource: &Resource, cx: &Context) -> DomainResult<Feed> {
        let feed = self
            .feed
            .as_ref()
            .ok_or_else(|| DomainError::internal("a live resource without a feed"))?;
        let request = FeedRequest::new(
            [self.event()],
            FeedFilter::Resource(resource.id().to_string()),
        )?;
        feed.subscribe(request, cx).await
    }
}

impl<A> Clone for LiveResource<A> {
    fn clone(&self) -> Self {
        Self {
            param: self.param.clone(),
            read: self.read.clone(),
            feed: self.feed.clone(),
            aggregate: PhantomData,
        }
    }
}

impl<A: Aggregate> fmt::Debug for LiveResource<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveResource")
            .field("event", &self.event())
            .field("param", &self.param)
            .field("feed", &self.feed.is_some())
            .finish_non_exhaustive()
    }
}

/// What a live resource sends its client.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum LiveUpdate {
    /// The client's copy cannot be patched to `version`: it re-reads the resource.
    Reset { version: Version },
    /// The RFC 6902 operations that turn the previous version into `version`.
    Patch {
        version: Version,
        changes: serde_json::Value,
    },
}

/// The version a live resource's client has reached, and what each `<kind>.updated` it
/// follows means for it (ADR-022, decision 11).
///
/// Patches arrive in order of their versions only if nothing is lost or reordered on
/// the way, which no feed promises (the NATS source may reorder). So a patch is sent
/// only when it produces exactly the next version; one at or below the version reached
/// is already in the client's copy and dropped; one further ahead means a patch was
/// missed, and the client is told to re-read.
///
/// ```
/// use jenny_core::port::Version;
/// use jenny_core::streams::{LiveUpdate, LiveVersions};
///
/// // A client at version 2 of a resource now at 3: it re-reads first.
/// let (mut versions, first) = LiveVersions::start(Some(Version::new(2)), Version::new(3));
/// assert_eq!(first, Some(LiveUpdate::Reset { version: Version::new(3) }));
/// let patch = serde_json::json!({ "id": "n-1", "version": 4, "changes": [] });
/// assert_eq!(
///     versions.patch(&patch),
///     Some(LiveUpdate::Patch { version: Version::new(4), changes: serde_json::json!([]) }),
/// );
/// assert_eq!(versions.at(), Version::new(4));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveVersions {
    at: Version,
}

/// The part of an [`Updated`](crate::port::Updated) payload a live resource reads.
#[derive(Deserialize)]
struct Patch {
    version: Version,
    changes: serde_json::Value,
}

impl LiveVersions {
    /// A stream starting at `current`, the version read after subscribing, for a client
    /// at `client` (`None` when it said nothing): [`LiveUpdate::Reset`] first unless the
    /// two are the same.
    pub fn start(client: Option<Version>, current: Version) -> (Self, Option<LiveUpdate>) {
        let first = (client != Some(current)).then_some(LiveUpdate::Reset { version: current });
        (Self { at: current }, first)
    }

    /// The version the client has, or is told to re-read, so far.
    pub fn at(&self) -> Version {
        self.at
    }

    /// What to send for an item of the feed, `None` for nothing: see
    /// [`patch`](Self::patch). Only [`FeedItem::Event`]s carry patches.
    pub fn next(&mut self, item: &FeedItem) -> Option<LiveUpdate> {
        match item {
            FeedItem::Event { payload, .. } => self.patch(payload),
            _ => None,
        }
    }

    /// What to send for an `<kind>.updated` payload (`{ "id", "version", "changes" }`):
    /// the patch when it produces the next version; nothing when its version is not
    /// past the one reached, or when it does not read as a patch (the next one then
    /// skips a version); a [`Reset`](LiveUpdate::Reset) to its version when it skips
    /// one, and the stream continues from there.
    pub fn patch(&mut self, payload: &serde_json::Value) -> Option<LiveUpdate> {
        let Patch { version, changes } = Patch::deserialize(payload).ok()?;
        if version <= self.at {
            return None;
        }
        let next = self.at.next();
        self.at = version;
        if version == next {
            Some(LiveUpdate::Patch { version, changes })
        } else {
            Some(LiveUpdate::Reset { version })
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn v(version: u64) -> Version {
        Version::new(version)
    }

    fn updated(version: u64) -> serde_json::Value {
        json!({
            "id": "n-1",
            "version": version,
            "changes": [{ "op": "replace", "path": "/title", "value": format!("v{version}") }],
        })
    }

    fn sent(versions: &mut LiveVersions, version: u64) -> Option<LiveUpdate> {
        versions.patch(&updated(version))
    }

    #[test]
    fn an_up_to_date_client_gets_no_reset_and_consecutive_patches() {
        let (mut versions, first) = LiveVersions::start(Some(v(3)), v(3));
        assert_eq!(first, None);
        for version in 4..=6 {
            assert_eq!(
                sent(&mut versions, version),
                Some(LiveUpdate::Patch {
                    version: v(version),
                    changes: updated(version)["changes"].clone(),
                })
            );
        }
        assert_eq!(versions.at(), v(6));
    }

    #[test]
    fn a_client_behind_ahead_or_silent_resets_to_the_current_version() {
        for client in [Some(v(1)), Some(v(9)), None] {
            let (versions, first) = LiveVersions::start(client, v(3));
            assert_eq!(
                first,
                Some(LiveUpdate::Reset { version: v(3) }),
                "{client:?}"
            );
            assert_eq!(versions.at(), v(3));
        }
    }

    #[test]
    fn patches_already_read_are_dropped_and_a_gap_resets() {
        let (mut versions, _) = LiveVersions::start(Some(v(3)), v(3));
        // Buffered between subscribing and reading: already in the copy read.
        assert_eq!(sent(&mut versions, 2), None);
        assert_eq!(sent(&mut versions, 3), None);
        // 4 was lost: re-read at 5, then go on from there.
        assert_eq!(
            sent(&mut versions, 5),
            Some(LiveUpdate::Reset { version: v(5) })
        );
        assert!(matches!(
            sent(&mut versions, 6),
            Some(LiveUpdate::Patch { version, .. }) if version == v(6)
        ));
        // A late 4 is never sent.
        assert_eq!(sent(&mut versions, 4), None);
    }

    #[test]
    fn a_payload_that_is_no_patch_is_skipped_and_its_gap_resets() {
        let (mut versions, _) = LiveVersions::start(Some(v(1)), v(1));
        assert_eq!(versions.patch(&json!({ "id": "n-1" })), None);
        assert_eq!(versions.next(&FeedItem::Lagged), None);
        assert_eq!(versions.at(), v(1));
        assert_eq!(
            sent(&mut versions, 3),
            Some(LiveUpdate::Reset { version: v(3) })
        );
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Note {
        id: u32,
    }

    impl Aggregate for Note {
        type Id = u32;
        const KIND: &'static str = "note";
        fn id(&self) -> u32 {
            self.id
        }
    }

    #[tokio::test]
    async fn the_read_gets_a_parsed_id_and_an_unparsable_one_is_not_found() {
        let live = LiveResource::<Note>::of("id", |id: u32, _cx| async move {
            Ok((v(u64::from(id)), Resource::new("Note", id.to_string())))
        });
        assert!(live.validate().is_err(), "no feed");
        let (version, resource) = live.read("7", Context::new()).await.unwrap();
        assert_eq!((version, resource.id()), (v(7), "7"));
        assert!(matches!(
            live.read("seven", Context::new()).await,
            Err(DomainError::NotFound)
        ));
        let other = LiveResource::<Note>::of("id", |id: u32, _cx| async move {
            Ok((v(1), Resource::new("Note", format!("note-{id}"))))
        });
        assert!(matches!(
            other.read("7", Context::new()).await,
            Err(DomainError::Internal { .. })
        ));
        let live = live.feed(Arc::new(crate::memory::MemoryFeed::new()));
        assert!(live.validate().is_ok());
        assert!(
            LiveResource::<Note>::of(" ", |_id: u32, _cx| async { Err(DomainError::not_found()) })
                .feed(Arc::new(crate::memory::MemoryFeed::new()))
                .validate()
                .is_err()
        );
    }
}
