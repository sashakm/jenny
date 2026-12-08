//! The domain failure vocabulary.

use std::time::Duration;

use thiserror::Error;

use super::identity::{AuthenticationError, AuthorizationError};
use super::validation::{ValidationErrors, ValidationIssue};

/// What caused an [`Internal`](DomainError::Internal) failure, kept for the logs.
pub type ErrorSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// What went wrong, phrased in domain terms rather than protocol terms.
///
/// A use case returns this (or an error convertible into it); each inbound adapter
/// translates it into its own protocol's failure representation. The variants are
/// deliberately few: they are the categories that every protocol can express.
///
/// | Variant | HTTP | gRPC |
/// |---|---|---|
/// | [`NotFound`](Self::NotFound) | 404 | `NOT_FOUND` |
/// | [`Invalid`](Self::Invalid) | 400 | `INVALID_ARGUMENT` |
/// | [`Unauthenticated`](Self::Unauthenticated) | 401 | `UNAUTHENTICATED` |
/// | [`Forbidden`](Self::Forbidden) | 403 | `PERMISSION_DENIED` |
/// | [`Conflict`](Self::Conflict) | 409 | `ABORTED` |
/// | [`Stale`](Self::Stale) | 412 | `FAILED_PRECONDITION` |
/// | [`Internal`](Self::Internal) | 500 | `INTERNAL` |
/// | [`Unavailable`](Self::Unavailable) | 503, `Retry-After` | `UNAVAILABLE`, `grpc-retry-pushback-ms` |
/// | [`Unprocessable`](Self::Unprocessable) | 422 | `INVALID_ARGUMENT` |
#[derive(Debug, Error)]
pub enum DomainError {
    /// The addressed thing does not exist.
    #[error("not found")]
    NotFound,

    /// The input broke a domain rule or invariant. `issues` lists what was wrong field
    /// by field when the failure came from [`Validate`](super::Validate), so an adapter
    /// can report each one; it is empty otherwise.
    #[error("invalid: {detail}")]
    Invalid {
        detail: String,
        issues: Vec<ValidationIssue>,
    },

    /// The caller could not be identified.
    #[error("unauthenticated: {detail}")]
    Unauthenticated { detail: String },

    /// The caller is known but may not do this.
    #[error("forbidden: {detail}")]
    Forbidden { detail: String },

    /// The operation conflicts with the current state — a duplicate, or another writer
    /// saving first while this one was working.
    #[error("conflict: {detail}")]
    Conflict { detail: String },

    /// The caller said which version it expected, and that is no longer the current
    /// one. Distinct from [`Conflict`](Self::Conflict) because the caller asked to be
    /// told: it sent a precondition (an HTTP `If-Match`), and the answer is that it
    /// failed, so the caller should re-read before trying again.
    #[error("stale: {detail}")]
    Stale { detail: String },

    /// Something failed that the caller can do nothing about. `source` is the error
    /// behind it, so the whole chain reaches the logs even though none of it reaches
    /// the caller.
    #[error("internal error: {detail}")]
    Internal {
        detail: String,
        #[source]
        source: Option<ErrorSource>,
    },

    /// Something the answer depends on is not available right now, and asking again
    /// after `retry_after` may succeed: an authorizer that cannot decide because its
    /// stored scopes are stale ([`AuthorizationError::Unavailable`]), or an identity
    /// source that is down ([`AuthenticationError::Unavailable`]). Unlike
    /// [`Internal`](Self::Internal) it is expected and recoverable, and unlike
    /// [`Forbidden`](Self::Forbidden) it is not final. The detail is for the logs, as an
    /// internal failure's is.
    #[error("unavailable: {detail}")]
    Unavailable {
        detail: String,
        retry_after: Duration,
    },

    /// The request is well formed and understood, and a domain rule still refuses it:
    /// following yourself, closing an order that has shipped. Use
    /// [`Invalid`](Self::Invalid) when the request itself is malformed or its input
    /// breaks an invariant of its own (a missing field, a title too long); use this when
    /// the input is fine on its own and the domain will not apply it. Like `Invalid` it
    /// is final: sending the same request again cannot succeed.
    #[error("unprocessable: {detail}")]
    Unprocessable { detail: String },
}

impl DomainError {
    pub fn not_found() -> Self {
        Self::NotFound
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::Invalid {
            detail: detail.into(),
            issues: Vec::new(),
        }
    }

    pub fn unauthenticated(detail: impl Into<String>) -> Self {
        Self::Unauthenticated {
            detail: detail.into(),
        }
    }

    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self::Forbidden {
            detail: detail.into(),
        }
    }

    pub fn conflict(detail: impl Into<String>) -> Self {
        Self::Conflict {
            detail: detail.into(),
        }
    }

    pub fn stale(detail: impl Into<String>) -> Self {
        Self::Stale {
            detail: detail.into(),
        }
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self::Internal {
            detail: detail.into(),
            source: None,
        }
    }

    /// Well formed, and refused by a domain rule; see [`Unprocessable`](Self::Unprocessable).
    pub fn unprocessable(detail: impl Into<String>) -> Self {
        Self::Unprocessable {
            detail: detail.into(),
        }
    }

    /// Not available right now; worth asking again after `retry_after`.
    pub fn unavailable(detail: impl Into<String>, retry_after: Duration) -> Self {
        Self::Unavailable {
            detail: detail.into(),
            retry_after,
        }
    }

    /// How long to wait before asking again, when [`Unavailable`](Self::Unavailable).
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Unavailable { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }

    /// An internal failure caused by `source`, whose message becomes the detail.
    pub fn internal_from(source: impl Into<ErrorSource>) -> Self {
        let source = source.into();
        Self::Internal {
            detail: source.to_string(),
            source: Some(source),
        }
    }

    /// The variant as a stable, low-cardinality label — `"not_found"`, `"conflict"` —
    /// for metrics and span fields, where the detail text would explode the series.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Invalid { .. } => "invalid",
            Self::Unauthenticated { .. } => "unauthenticated",
            Self::Forbidden { .. } => "forbidden",
            Self::Conflict { .. } => "conflict",
            Self::Stale { .. } => "stale",
            Self::Internal { .. } => "internal",
            Self::Unavailable { .. } => "unavailable",
            Self::Unprocessable { .. } => "unprocessable",
        }
    }

    /// The message and every cause below it, `outer: inner: innermost`. What an
    /// adapter logs for an internal failure.
    pub fn report(&self) -> String {
        let mut report = self.to_string();
        let mut cause = std::error::Error::source(self);
        while let Some(error) = cause {
            let message = error.to_string();
            // `anyhow` repeats its own context in `Display`; skip what is already there.
            if !report.ends_with(&message) {
                report.push_str(": ");
                report.push_str(&message);
            }
            cause = error.source();
        }
        report
    }
}

/// The result a use case produces unless it defines a narrower error type.
pub type DomainResult<T> = Result<T, DomainError>;

impl From<AuthenticationError> for DomainError {
    /// [`Unauthenticated`](AuthenticationError::Unauthenticated) stays unauthenticated.
    /// [`Unavailable`](AuthenticationError::Unavailable) says nothing about the caller,
    /// only that something it depends on is down for now, so it stays unavailable, with
    /// its `retry_after`: a use case's own authentication call is answered as its
    /// protocol's "try again later" (503 with `Retry-After`, `UNAVAILABLE` with
    /// `grpc-retry-pushback-ms`, a delayed redelivery), exactly like an unavailable
    /// authorization, rather than as a 401 or a 500.
    fn from(error: AuthenticationError) -> Self {
        match error {
            AuthenticationError::Unauthenticated(reason) => Self::unauthenticated(reason),
            AuthenticationError::Unavailable {
                reason,
                retry_after,
            } => Self::unavailable(reason, retry_after),
        }
    }
}

impl From<AuthorizationError> for DomainError {
    /// [`Denied`](AuthorizationError::Denied) is [`Forbidden`](Self::Forbidden);
    /// [`Unavailable`](AuthorizationError::Unavailable) stays unavailable, with its
    /// `retry_after`, so every adapter answers it as its protocol's "try again later"
    /// rather than as a final refusal.
    fn from(error: AuthorizationError) -> Self {
        match error {
            AuthorizationError::Unavailable {
                reason,
                retry_after,
            } => Self::unavailable(reason, retry_after),
            denied => Self::forbidden(denied.reason()),
        }
    }
}

impl From<anyhow::Error> for DomainError {
    fn from(error: anyhow::Error) -> Self {
        Self::internal_from(error)
    }
}

impl From<ValidationErrors> for DomainError {
    fn from(errors: ValidationErrors) -> Self {
        Self::Invalid {
            detail: errors.to_string(),
            issues: errors.issues().to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructors_pick_the_right_variant() {
        assert!(matches!(DomainError::not_found(), DomainError::NotFound));
        assert!(matches!(
            DomainError::conflict("duplicate title"),
            DomainError::Conflict { .. }
        ));
        assert!(
            DomainError::invalid("missing field 'title'")
                .to_string()
                .contains("missing field 'title'")
        );
    }

    #[test]
    fn unprocessable_is_its_own_kind() {
        let err = DomainError::unprocessable("you cannot follow yourself");
        assert!(
            matches!(&err, DomainError::Unprocessable { detail } if detail == "you cannot follow yourself")
        );
        assert_eq!(err.kind(), "unprocessable");
        assert_eq!(err.retry_after(), None);
        assert_eq!(err.to_string(), "unprocessable: you cannot follow yourself");
    }

    #[test]
    fn authentication_failure_maps_to_unauthenticated_or_unavailable() {
        let err: DomainError = AuthenticationError::unauthenticated("bad token").into();
        assert!(matches!(err, DomainError::Unauthenticated { .. }));
        let err: DomainError = AuthenticationError::unavailable(
            "introspection timed out",
            std::time::Duration::from_secs(5),
        )
        .into();
        assert!(
            matches!(&err, DomainError::Unavailable { detail, retry_after }
                if detail == "introspection timed out"
                    && *retry_after == std::time::Duration::from_secs(5)),
            "{err:?}"
        );
        assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(5)));
    }

    #[test]
    fn a_denial_maps_to_forbidden_and_an_unavailable_answer_to_unavailable() {
        let err: DomainError = AuthorizationError::denied("nope").into();
        assert!(matches!(&err, DomainError::Forbidden { detail } if detail == "nope"));
        assert_eq!(err.retry_after(), None);

        let err: DomainError =
            AuthorizationError::unavailable("scopes stale", Duration::from_secs(10)).into();
        assert!(
            matches!(&err, DomainError::Unavailable { detail, retry_after }
                if detail == "scopes stale" && *retry_after == Duration::from_secs(10)),
            "{err:?}"
        );
        assert_eq!(err.kind(), "unavailable");
        assert_eq!(err.retry_after(), Some(Duration::from_secs(10)));
        assert_eq!(err.to_string(), "unavailable: scopes stale");
    }

    #[test]
    fn anyhow_maps_to_internal_and_keeps_the_chain() {
        let root = std::io::Error::other("connection refused");
        let err: DomainError = anyhow::Error::new(root).context("loading note 7").into();
        assert!(matches!(
            err,
            DomainError::Internal {
                source: Some(_),
                ..
            }
        ));
        assert!(err.to_string().contains("loading note 7"));
        assert_eq!(
            err.report(),
            "internal error: loading note 7: connection refused"
        );
    }

    #[test]
    fn validation_errors_keep_their_issues() {
        let mut errors = ValidationErrors::default();
        errors.push_field("title", "must not be empty");
        errors.push("too large");
        let DomainError::Invalid { detail, issues } = errors.into() else {
            panic!("expected Invalid");
        };
        assert_eq!(detail, "title: must not be empty; too large");
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].field.as_deref(), Some("title"));
    }
}
