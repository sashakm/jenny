//! Inputs of `jenny-persistence`'s targets.

use arbitrary::{Arbitrary, Result, Unstructured};
use jenny_core::domain::query::Criteria;

use crate::core::criteria;

/// `Criteria` over paths mostly from the target's allowlist, its columns (which are not
/// paths) and near misses.
#[derive(Debug)]
pub struct SqlCriteria(pub Criteria);

impl<'a> Arbitrary<'a> for SqlCriteria {
    crate::seeded!(SqlCriteria::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let mut paths: Vec<&str> = jenny_persistence::fuzzing::ALLOWED
            .iter()
            .map(|(path, _, _)| *path)
            .collect();
        paths.extend([
            "is_done",
            "created_at",
            "a.name",
            "n.score",
            "author",
            "author.name.first",
            "Title",
        ]);
        Ok(Self(criteria(u, &paths)?))
    }
}

impl SqlCriteria {
    /// A query string that parses.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        Criteria::from_query(&String::from_utf8_lossy(raw))
            .map(Self)
            .map_err(|_| arbitrary::Error::IncorrectFormat)
    }
}
