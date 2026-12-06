//! A file's name in the drop folder: the one rule the folder has.
//!
//! A file is not an aggregate (bytes, not a document with a version), so there is no
//! `#[derive(Aggregate)]` here. What the domain guards is where a file may go.

use jenny::{DomainError, DomainResult};

/// Where a file sits in the folder: `report.pdf`, or `2026/q4/report.pdf` in a
/// subfolder.
///
/// `/`-separated segments, none of them empty, `.` or `..`, with no `\` and no control
/// characters, at most [`MAX_LEN`](Self::MAX_LEN) bytes. So a name can never climb out
/// of the folder (`../secrets`), nor mean something else on a store that reads `\` as a
/// separator, and every name the API accepts is one key in every object store.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileName(String);

impl FileName {
    /// S3 allows 1024-byte keys; this leaves room for the deployment's key prefix.
    pub const MAX_LEN: usize = 512;

    pub fn new(raw: impl Into<String>) -> DomainResult<Self> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(DomainError::invalid("a file needs a name"));
        }
        if raw.len() > Self::MAX_LEN {
            return Err(DomainError::invalid(format!(
                "a file name is at most {} bytes",
                Self::MAX_LEN
            )));
        }
        let well_formed = raw
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
            && !raw.chars().any(|c| c == '\\' || c.is_control());
        if !well_formed {
            return Err(DomainError::invalid(format!(
                "`{}` is not a file name: use `/`-separated segments, none of them empty, \
                 `.` or `..`, without `\\` or control characters",
                raw.escape_debug()
            )));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for FileName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_a_path_inside_the_folder() {
        for good in [
            "report.pdf",
            "2026/q4/report.pdf",
            ".env",
            "a b/ü.txt",
            "x..y",
        ] {
            assert_eq!(FileName::new(good).unwrap().as_str(), good);
        }
    }

    #[test]
    fn a_name_that_is_empty_or_climbs_out_is_refused() {
        for bad in [
            "",
            "..",
            ".",
            "../secrets",
            "a/../../secrets",
            "a/./b",
            "/etc/passwd",
            "a/",
            "a//b",
            "..\\secrets",
            "a\nb",
            "a\0b",
        ] {
            let err = FileName::new(bad).unwrap_err();
            assert!(matches!(err, DomainError::Invalid { .. }), "{bad:?}: {err}");
        }
        assert!(FileName::new("x".repeat(FileName::MAX_LEN + 1)).is_err());
    }
}
