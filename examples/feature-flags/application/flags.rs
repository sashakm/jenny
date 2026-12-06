//! The flag use cases, and the one feature a flag decides.

use std::sync::Arc;

use jenny::{Context, Criteria, DomainError, DomainResult, Loaded, StoreExt, Version, use_cases};

use crate::domain::model::{Flag, FlagName, Rollout};
use crate::domain::port::FlagStore;

/// The flag that switches [`Flags::greeting`] to its new wording.
pub const NEW_GREETING: &str = "new-greeting";

/// What a flag is to be set to.
pub struct SetFlag {
    pub name: FlagName,
    pub enabled: bool,
    pub rollout: Option<Rollout>,
}

/// A flag as set, and whether setting it made it.
pub struct Set {
    pub flag: Loaded<Flag>,
    pub created: bool,
}

/// A greeting, and whether the new wording was chosen.
pub struct Greeting {
    pub text: String,
    pub new: bool,
}

/// Everything the service does with flags.
#[derive(Clone)]
pub struct Flags {
    store: Arc<FlagStore>,
}

#[use_cases]
impl Flags {
    pub fn new(store: Arc<FlagStore>) -> Self {
        Self { store }
    }

    /// Every flag, filtered and sorted as asked (in memory, as `NatsKv` lists).
    pub async fn list(&self, criteria: &Criteria, _cx: &Context) -> DomainResult<Vec<Flag>> {
        self.store.list(criteria).await
    }

    pub async fn fetch(&self, name: FlagName, _cx: &Context) -> DomainResult<Loaded<Flag>> {
        self.store.load(&name).await
    }

    /// Set a flag, creating it if there is none.
    ///
    /// With `expected` (an HTTP `If-Match`), only the flag at that version is changed:
    /// one changed since, or one that does not exist, is [`Stale`](DomainError::Stale).
    /// The check is the bucket's compare-and-swap, so two replicas writing the same
    /// flag at once cannot both win.
    pub async fn set(
        &self,
        cmd: SetFlag,
        expected: Option<Version>,
        _cx: &Context,
    ) -> DomainResult<Set> {
        let SetFlag {
            name,
            enabled,
            rollout,
        } = cmd;
        if expected.is_none() && self.store.find(&name).await?.is_none() {
            let flag = Flag::new(name.clone(), enabled, rollout);
            match self.store.insert(flag).await {
                Ok(flag) => {
                    return Ok(Set {
                        flag,
                        created: true,
                    });
                }
                // Someone created it since the read: this unconditional set then changes
                // theirs, as it would have had it come a moment later.
                Err(DomainError::Conflict { .. }) => {}
                Err(other) => return Err(other),
            }
        }
        let changed = self
            .store
            .change(&name, |flag| {
                flag.set(enabled, rollout);
                Ok(())
            })
            .expecting(expected)
            .await;
        match changed {
            Ok(changed) => Ok(Set {
                flag: changed.aggregate,
                created: false,
            }),
            // `If-Match` on something that is not there fails, as in HTTP.
            Err(DomainError::NotFound) if expected.is_some() => Err(DomainError::stale(format!(
                "there is no flag `{name}` to match"
            ))),
            Err(other) => Err(other),
        }
    }

    /// Greet `who`, in the new wording when [`NEW_GREETING`] is on for them.
    ///
    /// The flag is read on every call, not cached: a flag flipped on one replica changes
    /// the answer of every other at once, which is what a shared bucket is for. A read
    /// is one key from NATS, so that is cheap. No flag at all is the same as off.
    pub async fn greeting(&self, who: Option<String>, _cx: &Context) -> DomainResult<Greeting> {
        let name = FlagName::new(NEW_GREETING)?;
        let new = self
            .store
            .find(&name)
            .await?
            .is_some_and(|flag| flag.is_on_for(who.as_deref()));
        let who = who.as_deref().unwrap_or("there");
        let text = if new {
            format!("Hey {who}, welcome back!")
        } else {
            format!("Hello, {who}.")
        };
        Ok(Greeting { text, new })
    }
}

#[cfg(test)]
mod tests {
    use jenny::memory::Memory;

    use super::*;

    fn flags() -> Flags {
        Flags::new(Arc::new(Memory::<Flag>::new()))
    }

    fn set(enabled: bool) -> SetFlag {
        SetFlag {
            name: FlagName::new(NEW_GREETING).unwrap(),
            enabled,
            rollout: None,
        }
    }

    #[tokio::test]
    async fn setting_creates_then_changes() {
        let flags = flags();
        let cx = Context::new();
        let first = flags.set(set(true), None, &cx).await.unwrap();
        assert!(first.created);
        let second = flags.set(set(false), None, &cx).await.unwrap();
        assert!(!second.created);
        assert_eq!(second.flag.version(), first.flag.version().next());
        assert!(!second.flag.enabled());
    }

    #[tokio::test]
    async fn if_match_needs_the_current_version_and_an_existing_flag() {
        let flags = flags();
        let cx = Context::new();
        let missing = flags.set(set(true), Some(Version::FIRST), &cx).await;
        assert!(matches!(missing, Err(DomainError::Stale { .. })));

        let created = flags
            .set(set(true), None, &cx)
            .await
            .unwrap()
            .flag
            .version();
        flags.set(set(false), Some(created), &cx).await.unwrap();
        let stale = flags.set(set(true), Some(created), &cx).await;
        assert!(matches!(stale, Err(DomainError::Stale { .. })));
    }

    #[tokio::test]
    async fn setting_a_flag_someone_just_created_changes_theirs() {
        let store = Arc::new(Memory::<Flag>::new());
        let flags = Flags::new(store.clone());
        let cx = Context::new();
        // As if created between `set`'s read and its insert: the insert conflicts.
        let racing = Arc::new(RacingStore {
            inner: store.clone(),
        });
        let flags_racing = Flags::new(racing);
        let set = flags_racing.set(set(false), None, &cx).await.unwrap();
        assert!(!set.created);
        assert!(!set.flag.enabled());
        assert_eq!(set.flag.version(), Version::FIRST.next());
        assert!(
            !flags
                .fetch(set.flag.name().clone(), &cx)
                .await
                .unwrap()
                .enabled()
        );
    }

    /// A store where a flag appears between a `find` that saw none and the `insert`.
    struct RacingStore {
        inner: Arc<Memory<Flag>>,
    }

    #[async_trait::async_trait]
    impl jenny::Store<Flag> for RacingStore {
        async fn find(&self, id: &FlagName) -> DomainResult<Option<Loaded<Flag>>> {
            self.inner.find(id).await
        }

        async fn insert(&self, flag: Flag) -> DomainResult<Loaded<Flag>> {
            let theirs = Flag::new(flag.name().clone(), true, None);
            self.inner.insert(theirs).await?;
            self.inner.insert(flag).await
        }

        async fn save(&self, flag: Loaded<Flag>) -> DomainResult<Loaded<Flag>> {
            self.inner.save(flag).await
        }

        async fn remove(&self, id: &FlagName, expected: Option<Version>) -> DomainResult<Flag> {
            self.inner.remove(id, expected).await
        }

        async fn list(&self, criteria: &Criteria) -> DomainResult<Vec<Flag>> {
            self.inner.list(criteria).await
        }
    }

    #[tokio::test]
    async fn the_greeting_follows_the_flag() {
        let flags = flags();
        let cx = Context::new();
        let who = || Some("ada".to_string());
        assert!(!flags.greeting(who(), &cx).await.unwrap().new, "no flag");
        flags.set(set(true), None, &cx).await.unwrap();
        let greeting = flags.greeting(who(), &cx).await.unwrap();
        assert!(greeting.new);
        assert_eq!(greeting.text, "Hey ada, welcome back!");
        flags.set(set(false), None, &cx).await.unwrap();
        assert_eq!(
            flags.greeting(None, &cx).await.unwrap().text,
            "Hello, there."
        );
    }
}
