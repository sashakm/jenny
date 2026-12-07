//! The people use cases: joining, and following.

use std::sync::Arc;

use jenny::{Context, DomainResult, Loaded, StoreExt, use_cases};

use crate::domain::model::{
    DisplayName, Follow, FollowError, Handle, Person, Suggestion, SuggestionLimit,
};
use crate::domain::port::{FollowGraph, PersonStore};

/// Someone joining.
pub struct Join {
    pub handle: Handle,
    pub display_name: DisplayName,
}

/// Everything the service does with people.
#[derive(Clone)]
pub struct People {
    people: Arc<PersonStore>,
    graph: Arc<dyn FollowGraph>,
}

#[use_cases]
impl People {
    pub fn new(people: Arc<PersonStore>, graph: Arc<dyn FollowGraph>) -> Self {
        Self { people, graph }
    }

    /// A handle that is taken is a conflict (409). Nothing goes into the graph: a
    /// person is in it from their first follow, either way.
    pub async fn join(&self, cmd: Join, _cx: &Context) -> DomainResult<Loaded<Person>> {
        self.people
            .insert(Person::new(cmd.handle, cmd.display_name))
            .await
    }

    pub async fn fetch(&self, handle: Handle, _cx: &Context) -> DomainResult<Loaded<Person>> {
        self.people.load(&handle).await
    }

    /// `who` follows `whom`. Themselves is refused before anything is read; either of
    /// them unknown is not found (404).
    ///
    /// The people are read from the store and the follow written to the graph: two
    /// systems in one database, but not one transaction (graph writes cannot yet commit
    /// with a store's, ADR-019). Nothing is written to the store, so there is nothing
    /// to leave half done, and the graph's write is idempotent: a retry is safe.
    pub async fn follow(
        &self,
        who: Handle,
        whom: Handle,
        _cx: &Context,
    ) -> Result<(), FollowError> {
        let follow = Follow::new(who, whom)?;
        self.both_exist(&follow).await?;
        Ok(self.graph.follow(&follow).await?)
    }

    /// `who` no longer follows `whom`; done already if they did not. The same rules
    /// as [`follow`](Self::follow).
    pub async fn unfollow(
        &self,
        who: Handle,
        whom: Handle,
        _cx: &Context,
    ) -> Result<(), FollowError> {
        let follow = Follow::new(who, whom)?;
        self.both_exist(&follow).await?;
        Ok(self.graph.unfollow(&follow).await?)
    }

    /// Whom `who` follows, by handle.
    pub async fn follows(&self, who: Handle, _cx: &Context) -> DomainResult<Vec<Handle>> {
        self.people.load(&who).await?;
        self.graph.follows(&who).await
    }

    /// Who follows `whom`, by handle.
    pub async fn followers(&self, whom: Handle, _cx: &Context) -> DomainResult<Vec<Handle>> {
        self.people.load(&whom).await?;
        self.graph.followers(&whom).await
    }

    /// Whom `who` might follow next: see [`FollowGraph::suggestions`].
    pub async fn suggestions(
        &self,
        who: Handle,
        limit: SuggestionLimit,
        _cx: &Context,
    ) -> DomainResult<Vec<Suggestion>> {
        self.people.load(&who).await?;
        self.graph.suggestions(&who, limit).await
    }
}

impl People {
    async fn both_exist(&self, follow: &Follow) -> DomainResult<()> {
        self.people.load(follow.who()).await?;
        self.people.load(follow.whom()).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! The rules around the graph, with a graph that only records what it was asked.
    //! What the graph answers is tested against AGE, in `example_test.rs`.

    use std::sync::Mutex;

    use async_trait::async_trait;
    use jenny::DomainError;
    use jenny::memory::Memory;

    use super::*;

    #[derive(Default)]
    struct Recorded(Mutex<Vec<String>>);

    #[async_trait]
    impl FollowGraph for Recorded {
        async fn follow(&self, follow: &Follow) -> DomainResult<()> {
            let mut calls = self.0.lock().unwrap();
            calls.push(format!("follow {} {}", follow.who(), follow.whom()));
            Ok(())
        }

        async fn unfollow(&self, follow: &Follow) -> DomainResult<()> {
            let mut calls = self.0.lock().unwrap();
            calls.push(format!("unfollow {} {}", follow.who(), follow.whom()));
            Ok(())
        }

        async fn follows(&self, _: &Handle) -> DomainResult<Vec<Handle>> {
            Ok(Vec::new())
        }

        async fn followers(&self, _: &Handle) -> DomainResult<Vec<Handle>> {
            Ok(Vec::new())
        }

        async fn suggestions(
            &self,
            _: &Handle,
            _: SuggestionLimit,
        ) -> DomainResult<Vec<Suggestion>> {
            Ok(Vec::new())
        }
    }

    fn handle(raw: &str) -> Handle {
        Handle::new(raw).unwrap()
    }

    async fn people() -> (People, Arc<Recorded>) {
        let graph = Arc::new(Recorded::default());
        let people = People::new(Arc::new(Memory::<Person>::new()), graph.clone());
        for name in ["ada", "bob"] {
            people
                .join(
                    Join {
                        handle: handle(name),
                        display_name: DisplayName::new(name).unwrap(),
                    },
                    &Context::new(),
                )
                .await
                .unwrap();
        }
        (people, graph)
    }

    #[tokio::test]
    async fn a_follow_between_two_people_reaches_the_graph() {
        let (people, graph) = people().await;
        let cx = Context::new();
        people
            .follow(handle("ada"), handle("bob"), &cx)
            .await
            .unwrap();
        people
            .unfollow(handle("ada"), handle("bob"), &cx)
            .await
            .unwrap();
        assert_eq!(
            *graph.0.lock().unwrap(),
            ["follow ada bob", "unfollow ada bob"]
        );
    }

    #[tokio::test]
    async fn following_yourself_or_a_stranger_writes_nothing() {
        let (people, graph) = people().await;
        let cx = Context::new();
        let yourself = people.follow(handle("ada"), handle("ada"), &cx).await;
        assert!(
            matches!(yourself, Err(FollowError::Yourself)),
            "{yourself:?}"
        );
        let yourself = people.unfollow(handle("ada"), handle("ada"), &cx).await;
        assert!(
            matches!(yourself, Err(FollowError::Yourself)),
            "{yourself:?}"
        );
        for (who, whom) in [("ada", "cy"), ("cy", "ada")] {
            let unknown = people.follow(handle(who), handle(whom), &cx).await;
            assert!(
                matches!(unknown, Err(FollowError::Domain(DomainError::NotFound))),
                "{unknown:?}"
            );
        }
        let unknown = people
            .suggestions(handle("cy"), SuggestionLimit::default(), &cx)
            .await;
        assert!(matches!(unknown, Err(DomainError::NotFound)), "{unknown:?}");
        assert!(graph.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_handle_is_taken_once() {
        let (people, _) = people().await;
        let again = people
            .join(
                Join {
                    handle: handle("ada"),
                    display_name: DisplayName::new("Another Ada").unwrap(),
                },
                &Context::new(),
            )
            .await;
        assert!(
            matches!(again, Err(DomainError::Conflict { .. })),
            "{again:?}"
        );
    }
}
