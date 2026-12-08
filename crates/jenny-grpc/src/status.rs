//! Failures, from the domain's vocabulary into gRPC's, decided once (ADR-021,
//! Decisions 10).

use std::time::Duration;

use jenny_core::domain::{AuthenticationError, DomainError, ValidationErrors, ValidationIssue};
use tonic::{Code, Status};
use tonic_types::{ErrorDetails, StatusExt as _};
use tracing::{error, warn};

/// The metadata key that carries the retry hint of an `UNAVAILABLE` answer, in
/// milliseconds, as gRPC's retry design (A6) names it.
pub const RETRY_PUSHBACK: &str = "grpc-retry-pushback-ms";

/// What a gRPC handler fails with: the `Problem` of this adapter.
///
/// Build it from a [`DomainError`] (`?` does), from an [`AuthenticationError`], or from
/// a [`Status`] of your own when no domain category fits. The conversion follows the
/// table in [`DomainError`]:
///
/// | `DomainError` | gRPC |
/// |---|---|
/// | `NotFound` | `NOT_FOUND` |
/// | `Invalid` | `INVALID_ARGUMENT`, each [`ValidationIssue`] in the message and as a `google.rpc.BadRequest` field violation |
/// | `Unauthenticated` | `UNAUTHENTICATED` |
/// | `Forbidden` | `PERMISSION_DENIED` |
/// | `Conflict` | `ABORTED` |
/// | `Stale` | `FAILED_PRECONDITION` |
/// | `Internal` | `INTERNAL`, with the detail and its causes logged and never sent |
/// | `Unavailable` | `UNAVAILABLE`, the retry hint in the message and in [`RETRY_PUSHBACK`]; the detail logged at `warn`, never sent |
/// | `Unprocessable` | `INVALID_ARGUMENT`: the request cannot succeed as sent, whatever the server's state (`FAILED_PRECONDITION` is `Stale`'s) |
///
/// [`AuthenticationError::Unavailable`] is `UNAVAILABLE` too, with the retry hint in the
/// message and, in milliseconds, in the [`RETRY_PUSHBACK`] metadata.
#[derive(Debug)]
pub struct GrpcError(Status);

/// What a gRPC handler returns.
pub type GrpcResult<T> = Result<T, GrpcError>;

impl GrpcError {
    /// The status sent to the client.
    pub fn status(&self) -> &Status {
        &self.0
    }

    pub fn into_status(self) -> Status {
        self.0
    }
}

impl std::fmt::Display for GrpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0.code(), self.0.message())
    }
}

impl std::error::Error for GrpcError {}

impl From<Status> for GrpcError {
    fn from(status: Status) -> Self {
        Self(status)
    }
}

impl From<GrpcError> for Status {
    fn from(error: GrpcError) -> Self {
        error.0
    }
}

impl From<DomainError> for GrpcError {
    fn from(error: DomainError) -> Self {
        Self(domain_status(error))
    }
}

impl From<ValidationErrors> for GrpcError {
    fn from(errors: ValidationErrors) -> Self {
        DomainError::from(errors).into()
    }
}

impl From<AuthenticationError> for GrpcError {
    fn from(error: AuthenticationError) -> Self {
        Self(authentication_status(&error))
    }
}

/// `error` as the status a client receives.
pub fn domain_status(error: DomainError) -> Status {
    match error {
        DomainError::NotFound => Status::not_found("not found"),
        DomainError::Invalid { detail, issues } => invalid(detail, &issues),
        DomainError::Unauthenticated { detail } => Status::unauthenticated(detail),
        DomainError::Forbidden { detail } => Status::permission_denied(detail),
        DomainError::Conflict { detail } => Status::aborted(detail),
        DomainError::Stale { detail } => Status::failed_precondition(detail),
        internal @ DomainError::Internal { .. } => {
            // The detail can name tables, hosts or secrets: it goes to the logs only.
            error!(error = %internal.report(), "internal error answering a gRPC call");
            Status::internal("internal error")
        }
        DomainError::Unavailable {
            detail,
            retry_after,
        } => {
            // Like an internal failure's, the detail is for operators; the caller gets
            // the code and when to ask again.
            warn!(error = %detail, "unavailable answering a gRPC call");
            unavailable("unavailable", retry_after)
        }
        // gRPC has no 422. The request cannot succeed as sent, whatever the server's
        // state, which is `INVALID_ARGUMENT`; `FAILED_PRECONDITION` is `Stale`'s.
        DomainError::Unprocessable { detail } => Status::invalid_argument(detail),
    }
}

/// `INVALID_ARGUMENT` with every issue in the message, and as field violations of a
/// `google.rpc.BadRequest` in the details, for clients that read those.
fn invalid(detail: String, issues: &[ValidationIssue]) -> Status {
    if issues.is_empty() {
        return Status::invalid_argument(detail);
    }
    let listed: Vec<String> = issues.iter().map(ToString::to_string).collect();
    let message = format!("{detail}: {}", listed.join("; "));
    let mut details = ErrorDetails::new();
    for issue in issues {
        details.add_bad_request_violation(
            issue.field.clone().unwrap_or_default(),
            issue.message.clone(),
        );
    }
    Status::with_error_details(Code::InvalidArgument, message, details)
}

/// A refused authentication as gRPC answers it: `UNAUTHENTICATED`, or `UNAVAILABLE`
/// with the retry hint when a source it depends on is down.
pub fn authentication_status(error: &AuthenticationError) -> Status {
    match error.retry_after() {
        Some(retry_after) => unavailable(error.reason(), retry_after),
        None => Status::unauthenticated(error.reason().to_string()),
    }
}

/// `UNAVAILABLE` saying `message` and when to retry, with `grpc-retry-pushback-ms`.
fn unavailable(message: &str, retry_after: Duration) -> Status {
    let millis = retry_after.as_millis().max(1);
    let mut status =
        Status::unavailable(format!("{message}; retry after {}", seconds(retry_after)));
    if let Ok(value) = millis.to_string().parse() {
        status.metadata_mut().insert(RETRY_PUSHBACK, value);
    }
    status
}

/// Whole seconds, at least one, as REST's `Retry-After` says it.
fn seconds(duration: Duration) -> String {
    let seconds = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    format!("{}s", seconds.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_domain_error_has_its_code() {
        for (error, code) in [
            (DomainError::not_found(), Code::NotFound),
            (DomainError::invalid("x"), Code::InvalidArgument),
            (DomainError::unauthenticated("x"), Code::Unauthenticated),
            (DomainError::forbidden("x"), Code::PermissionDenied),
            (DomainError::conflict("x"), Code::Aborted),
            (DomainError::stale("x"), Code::FailedPrecondition),
            (DomainError::internal("x"), Code::Internal),
            (
                DomainError::unavailable("x", Duration::from_secs(1)),
                Code::Unavailable,
            ),
            (DomainError::unprocessable("x"), Code::InvalidArgument),
        ] {
            assert_eq!(GrpcError::from(error).status().code(), code);
        }
    }

    #[test]
    fn unprocessable_is_invalid_argument_with_its_detail() {
        let status = domain_status(DomainError::unprocessable("you cannot follow yourself"));
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(status.message(), "you cannot follow yourself");
    }

    #[test]
    fn unavailable_carries_the_pushback_and_withholds_its_detail() {
        let status = domain_status(DomainError::unavailable(
            "scopes stale at db-7",
            Duration::from_millis(2_500),
        ));
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), "unavailable; retry after 3s");
        assert_eq!(status.metadata().get(RETRY_PUSHBACK).unwrap(), "2500");
        assert!(!format!("{status:?}").contains("db-7"));
    }

    /// A use case that authenticates on its own and finds its identity source down
    /// returns the `AuthenticationError` through `?`: `UNAVAILABLE` with the pushback, as
    /// for an unavailable authorization, not `INTERNAL`.
    #[test]
    fn a_use_case_whose_authentication_is_unavailable_is_unavailable() {
        fn use_case() -> Result<(), DomainError> {
            Err(AuthenticationError::unavailable(
                "introspection timed out at idp-3",
                Duration::from_millis(2_500),
            ))?
        }
        let status = domain_status(use_case().unwrap_err());
        assert_eq!(status.code(), Code::Unavailable);
        assert_eq!(status.message(), "unavailable; retry after 3s");
        assert_eq!(status.metadata().get(RETRY_PUSHBACK).unwrap(), "2500");
        assert!(!format!("{status:?}").contains("idp-3"));
    }

    #[test]
    fn an_internal_detail_is_never_sent() {
        let status = domain_status(DomainError::internal("password=hunter2 at db-7"));
        assert_eq!(status.message(), "internal error");
        assert!(!format!("{status:?}").contains("hunter2"));
    }

    #[test]
    fn validation_issues_are_listed_and_attached_as_field_violations() {
        let mut errors = ValidationErrors::default();
        errors.push_field("title", "must not be empty");
        errors.push_field("body", "is too long");
        let status = GrpcError::from(errors).into_status();
        assert_eq!(status.code(), Code::InvalidArgument);
        assert!(status.message().contains("title: must not be empty"));
        assert!(status.message().contains("body: is too long"));
        let details = status.get_error_details();
        let violations = &details.bad_request().unwrap().field_violations;
        assert_eq!(violations.len(), 2);
        assert_eq!(violations[0].field, "title");
    }

    #[test]
    fn an_unavailable_source_is_unavailable_with_a_retry_hint() {
        let status = authentication_status(&AuthenticationError::unavailable(
            "the identity provider is down",
            Duration::from_millis(1500),
        ));
        assert_eq!(status.code(), Code::Unavailable);
        assert!(status.message().contains("retry after 2s"));
        assert_eq!(status.metadata().get(RETRY_PUSHBACK).unwrap(), "1500");

        let refused = authentication_status(&AuthenticationError::unauthenticated("bad key"));
        assert_eq!(refused.code(), Code::Unauthenticated);
    }
}
