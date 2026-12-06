//! A feature flag: a name, whether it is on, and optionally for what share of callers.

use jenny::{Aggregate, DomainError, DomainResult};
use serde::{Deserialize, Serialize};

/// A flag's name, and its identity: `new-greeting`.
///
/// Lower-case ASCII letters, digits and `-`, starting with a letter, at most
/// [`MAX_LEN`](Self::MAX_LEN) characters. A name is a key in the NATS bucket, which
/// takes letters, digits and `-/_=.`; these rules keep well inside that, so any name the
/// API accepts can be stored. It deserialises through [`new`](Self::new), so a stored
/// name that breaks them fails to load.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct FlagName(String);

impl FlagName {
    pub const MAX_LEN: usize = 64;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        let well_formed = raw.len() <= Self::MAX_LEN
            && raw.starts_with(|c: char| c.is_ascii_lowercase())
            && raw
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !well_formed {
            return Err(DomainError::invalid(format!(
                "`{raw}` is not a flag name: use lower-case letters, digits and `-`, \
                 starting with a letter, at most {} characters",
                Self::MAX_LEN
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for FlagName {
    type Error = DomainError;

    fn try_from(raw: String) -> DomainResult<Self> {
        Self::new(raw)
    }
}

impl From<FlagName> for String {
    fn from(name: FlagName) -> Self {
        name.0
    }
}

impl std::fmt::Display for FlagName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The share of callers an enabled flag is on for: a percentage from 0 to 100.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Rollout(u32);

impl Rollout {
    pub const MAX: u32 = 100;

    pub fn new(percent: u32) -> DomainResult<Self> {
        if percent > Self::MAX {
            return Err(DomainError::invalid(format!(
                "a rollout is a percentage, from 0 to {}",
                Self::MAX
            )));
        }
        Ok(Self(percent))
    }

    pub fn percent(self) -> u32 {
        self.0
    }

    /// Whether `subject` is among the first `percent` of 100 buckets.
    ///
    /// The bucket is a hash of the flag's name and the subject, so one caller gets the
    /// same answer on every request and every replica, and two flags at 10% are on for
    /// different callers. FNV-1a, because it is the same in every build: std's hasher
    /// makes no such promise across Rust versions.
    fn includes(self, flag: &FlagName, subject: &str) -> bool {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in flag.as_str().bytes().chain(*b":").chain(subject.bytes()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash % 100 < u64::from(self.0)
    }
}

impl TryFrom<u32> for Rollout {
    type Error = DomainError;

    fn try_from(percent: u32) -> DomainResult<Self> {
        Self::new(percent)
    }
}

impl From<Rollout> for u32 {
    fn from(rollout: Rollout) -> Self {
        rollout.0
    }
}

/// The aggregate, stored as one key of the bucket under its name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Aggregate)]
pub struct Flag {
    #[aggregate(id)]
    name: FlagName,
    enabled: bool,
    /// `None`: on for everyone while enabled.
    rollout: Option<Rollout>,
}

impl Flag {
    pub fn new(name: FlagName, enabled: bool, rollout: Option<Rollout>) -> Self {
        Self {
            name,
            enabled,
            rollout,
        }
    }

    pub fn name(&self) -> &FlagName {
        &self.name
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn rollout(&self) -> Option<Rollout> {
        self.rollout
    }

    /// Turn it on or off, and set its rollout. A rollout kept while the flag is off
    /// applies again once it is on.
    pub fn set(&mut self, enabled: bool, rollout: Option<Rollout>) {
        self.enabled = enabled;
        self.rollout = rollout;
    }

    /// Whether the flag is on for `subject`, the caller it is asked about.
    ///
    /// Off when disabled; on for everyone when enabled without a rollout. With one, on
    /// for the subjects whose bucket it includes; an anonymous caller has no bucket, so
    /// only a rollout of 100% includes it.
    pub fn is_on_for(&self, subject: Option<&str>) -> bool {
        match (self.enabled, self.rollout, subject) {
            (false, _, _) => false,
            (true, None, _) => true,
            (true, Some(rollout), Some(subject)) => rollout.includes(&self.name, subject),
            (true, Some(rollout), None) => rollout.percent() == Rollout::MAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(enabled: bool, rollout: Option<u32>) -> Flag {
        Flag::new(
            FlagName::new("new-greeting").unwrap(),
            enabled,
            rollout.map(|p| Rollout::new(p).unwrap()),
        )
    }

    #[test]
    fn a_name_is_a_safe_key() {
        for good in ["a", "new-greeting", "v2-checkout"] {
            assert!(FlagName::new(good).is_ok(), "{good}");
        }
        for bad in ["", "New", "2fast", "a.b", "a/b", "a b", "ä"] {
            assert!(FlagName::new(bad).is_err(), "{bad:?}");
        }
        assert!(FlagName::new("a".repeat(FlagName::MAX_LEN + 1)).is_err());
    }

    #[test]
    fn a_rollout_is_a_percentage() {
        assert!(Rollout::new(0).is_ok());
        assert!(Rollout::new(100).is_ok());
        assert!(Rollout::new(101).is_err());
        let stored = serde_json::json!({ "name": "x", "enabled": true, "rollout": 101 });
        assert!(serde_json::from_value::<Flag>(stored).is_err());
    }

    #[test]
    fn off_is_off_and_on_without_a_rollout_is_on_for_everyone() {
        assert!(!flag(false, None).is_on_for(Some("ada")));
        assert!(!flag(false, Some(100)).is_on_for(Some("ada")));
        assert!(flag(true, None).is_on_for(Some("ada")));
        assert!(flag(true, None).is_on_for(None));
    }

    #[test]
    fn a_rollout_includes_about_its_share_and_always_the_same_callers() {
        let quarter = flag(true, Some(25));
        let included = (0..1_000)
            .filter(|i| quarter.is_on_for(Some(&format!("user-{i}"))))
            .count();
        assert!((200..300).contains(&included), "{included} of 1000");
        let ada = quarter.is_on_for(Some("ada"));
        assert!((0..10).all(|_| quarter.is_on_for(Some("ada")) == ada));
        assert!(!flag(true, Some(0)).is_on_for(Some("ada")));
        assert!(flag(true, Some(100)).is_on_for(Some("ada")));
        assert!(
            !quarter.is_on_for(None),
            "an anonymous caller has no bucket"
        );
        assert!(flag(true, Some(100)).is_on_for(None));
    }
}
