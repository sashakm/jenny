//! Outbound ports the domain owns.
//!
//! People are found by handle, so jenny's [`Store`] is their whole port. Who follows
//! whom is not an aggregate, and the questions asked of it are traversals ("whom do the
//! people I follow follow?"), which no `Store` can express. So it goes on a port of the
//! domain's own (ADR-019), in the domain's words, and `adapter/outbound/follows.rs`
//! answers it with a graph.

use async_trait::async_trait;
use jenny::{DomainResult, Store};

use super::model::{Follow, Handle, Person, Suggestion, SuggestionLimit};

/// Where people live.
pub type PersonStore = dyn Store<Person>;

/// Who follows whom.
///
/// Writes are idempotent: following twice leaves one follow, and unfollowing someone
/// not followed is done already. So a request that failed halfway can simply be sent
/// again. It knows handles only; whether a handle names a person is the store's to say.
#[async_trait]
pub trait FollowGraph: Send + Sync {
    async fn follow(&self, follow: &Follow) -> DomainResult<()>;

    async fn unfollow(&self, follow: &Follow) -> DomainResult<()>;

    /// Whom `who` follows, by handle.
    async fn follows(&self, who: &Handle) -> DomainResult<Vec<Handle>>;

    /// Who follows `whom`, by handle.
    async fn followers(&self, whom: &Handle) -> DomainResult<Vec<Handle>>;

    /// The people the people `who` follows follow, but `who` does not yet, nor `who`
    /// themselves: most shared follows first, then by handle; at most `limit`.
    async fn suggestions(
        &self,
        who: &Handle,
        limit: SuggestionLimit,
    ) -> DomainResult<Vec<Suggestion>>;
}
