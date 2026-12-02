//! Lifting the credentials a request presents, whatever its protocol (ADR-021, ADR-023).
//!
//! Getting a bearer token out of an `Authorization` header, or a client certificate out
//! of a trusted proxy's header, is the same work for a REST request and a gRPC call:
//! both arrive over HTTP, gRPC's metadata is HTTP/2 headers. So it is done once, here,
//! and both driving adapters call it, so their rules cannot drift apart. It names no
//! `http` type: a caller hands it a lookup that returns every value of a header (or
//! metadata entry) by its lowercase name, and a [`Connection`] with what the listener
//! knows: the peer's address, the certificate the TLS handshake verified, and which
//! proxies may forward one. That is the shape of [`trace::continue_from`].
//!
//! The rules, in order:
//!
//! 1. A forwarded-certificate header ([`ForwardedClientCertificates`]) is checked first:
//!    from anyone but a trusted proxy it refuses the request, whatever else it carries.
//! 2. An `Authorization` value with the `Bearer` or `ApiKey` scheme (case-insensitive)
//!    wins over any certificate. One that is present but unusable (an unknown scheme,
//!    nothing after the scheme, more than one value) is an error, never a fallback.
//! 3. Otherwise the certificate a trusted proxy forwarded, and from a trusted proxy
//!    nothing else: the connection's own certificate is the proxy's.
//! 4. Otherwise the connection's own verified certificate.
//!
//! Deciding whether the credentials are genuine is not done here: that is the
//! [`Authenticator`](crate::port::outbound::Authenticator) port's job.
//!
//! [`trace::continue_from`]: crate::trace::continue_from

use std::net::IpAddr;

use crate::domain::{AuthenticationError, ClientCertificate, Credentials};

mod forwarded;

pub use forwarded::{
    ForwardedCertificateFormat, ForwardedClientCertificates, NGINX_HEADER, NoTrustedProxies,
    XFCC_HEADER,
};

/// The header (and gRPC metadata) name credentials are read from.
pub const AUTHORIZATION: &str = "authorization";

/// The refusal reason of a request that needed credentials and presented none, as
/// ADR-026's `jenny.auth.failures` counts it. [`lift`] never returns it: absent
/// credentials are `Ok(None)`, and only the caller knows whether they were required.
pub const MISSING: &str = "missing";
/// The refusal reason of an unusable `Authorization` value or forwarded certificate.
pub const MALFORMED: &str = "malformed";
/// The refusal reason of a forwarded-certificate header from anyone but a trusted proxy.
pub const UNTRUSTED_PROXY: &str = "untrusted_proxy";

/// Every value of a header by its lowercase name, in order, as raw bytes.
type Lookup<'f, 'h> = dyn Fn(&str) -> Vec<&'h [u8]> + 'f;

/// What the listener knows about the connection a request arrived on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Connection<'a> {
    /// The TCP peer's address, never one a header claims (`X-Forwarded-For`).
    pub peer: Option<IpAddr>,
    /// The chain the connection's TLS handshake verified, if it presented one.
    pub certificate: Option<&'a ClientCertificate>,
    /// The proxies that may forward a client certificate. `None` when the feature is
    /// off for this listener: then either default header refuses the request.
    pub forwarded: Option<&'a ForwardedClientCertificates>,
}

/// Why [`lift`] refused a request: the error to answer with, and the reason ADR-026's
/// refusal counter records ([`MALFORMED`] or [`UNTRUSTED_PROXY`]).
#[derive(Debug)]
pub struct Refusal {
    pub(crate) reason: &'static str,
    pub(crate) error: AuthenticationError,
}

impl Refusal {
    /// [`MALFORMED`] or [`UNTRUSTED_PROXY`], a bounded metric label.
    pub fn reason(&self) -> &'static str {
        self.reason
    }

    pub fn error(&self) -> &AuthenticationError {
        &self.error
    }

    pub fn into_error(self) -> AuthenticationError {
        self.error
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// The credentials a request presents, by the rules of this module; `Ok(None)` when it
/// presents none.
///
/// `values` returns every value of a header by its lowercase name (an empty `Vec` when
/// there is none), as the bytes on the wire. A value that is not visible ASCII is
/// unusable, as `http`'s `HeaderValue::to_str` would have it.
///
/// ```
/// use jenny_core::credentials::{Connection, lift};
/// use jenny_core::domain::Credentials;
///
/// let headers = [("authorization", "Bearer abc")];
/// let values = |name: &str| -> Vec<&[u8]> {
///     headers.iter().filter(|(n, _)| *n == name).map(|(_, v)| v.as_bytes()).collect()
/// };
/// let credentials = lift(values, Connection::default())?;
/// assert_eq!(credentials, Some(Credentials::JsonWebToken("abc".into())));
/// # Ok::<(), jenny_core::credentials::Refusal>(())
/// ```
pub fn lift<'h>(
    values: impl Fn(&str) -> Vec<&'h [u8]>,
    connection: Connection<'_>,
) -> Result<Option<Credentials>, Refusal> {
    // Before the Authorization header: a forwarded certificate from the wrong peer is
    // refused whatever else the request carries.
    let forwarded = forwarded::lift(&values, connection.peer, connection.forwarded)?;
    if let Some(credentials) =
        from_authorization(values(AUTHORIZATION)).map_err(|error| Refusal {
            reason: MALFORMED,
            error,
        })?
    {
        return Ok(Some(credentials));
    }
    Ok(match forwarded {
        forwarded::Forwarded::Certificate(certificate) => {
            Some(Credentials::Certificate(certificate))
        }
        forwarded::Forwarded::FromProxy => None,
        forwarded::Forwarded::Absent => connection
            .certificate
            .cloned()
            .map(Credentials::Certificate),
    })
}

/// Read `Bearer …` or `ApiKey …` out of the `Authorization` values of a request.
///
/// `Ok(None)` when there is none at all. A value that is present but unusable (an
/// unknown scheme, nothing after the scheme, more than one value) is an error, so a typo
/// in a scheme name is never mistaken for an anonymous request. Scheme names are matched
/// case-insensitively, as RFC 9110 requires.
pub fn from_authorization<'h>(
    values: impl IntoIterator<Item = &'h [u8]>,
) -> Result<Option<Credentials>, AuthenticationError> {
    let malformed = |reason: &str| {
        AuthenticationError::unauthenticated(format!("malformed credentials: {reason}"))
    };

    let mut values = values.into_iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(malformed("more than one Authorization header"));
    }
    let (scheme, secret) = text(value)
        .and_then(|value| value.trim().split_once(' '))
        .map(|(scheme, secret)| (scheme, secret.trim()))
        .filter(|(_, secret)| !secret.is_empty())
        .ok_or_else(|| malformed("expected `<scheme> <credentials>`"))?;

    if scheme.eq_ignore_ascii_case("bearer") {
        Ok(Some(Credentials::JsonWebToken(secret.to_string())))
    } else if scheme.eq_ignore_ascii_case("apikey") {
        Ok(Some(Credentials::ApiKey(secret.to_string())))
    } else {
        Err(malformed("the scheme is neither Bearer nor ApiKey"))
    }
}

/// `value` as text when it is visible ASCII (and tabs), the rule of `http`'s
/// `HeaderValue::to_str`.
fn text(value: &[u8]) -> Option<&str> {
    value
        .iter()
        .all(|&b| b == b'\t' || (32..127).contains(&b))
        .then(|| std::str::from_utf8(value).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'h>(headers: &'h [(&'h str, &'h [u8])]) -> impl Fn(&str) -> Vec<&'h [u8]> {
        move |name| {
            headers
                .iter()
                .filter(|(header, _)| *header == name)
                .map(|(_, value)| *value)
                .collect()
        }
    }

    #[test]
    fn schemes_are_read_whatever_their_case() {
        for (value, expected) in [
            ("Bearer t", Credentials::JsonWebToken("t".into())),
            ("bearer  t ", Credentials::JsonWebToken("t".into())),
            ("ApiKey k", Credentials::ApiKey("k".into())),
            ("APIKEY k", Credentials::ApiKey("k".into())),
        ] {
            assert_eq!(
                from_authorization([value.as_bytes()]).unwrap(),
                Some(expected),
                "{value}"
            );
        }
    }

    #[test]
    fn an_unusable_authorization_is_malformed_never_anonymous() {
        assert_eq!(from_authorization([]).unwrap(), None);
        for values in [
            vec![&b"Basic x"[..]],
            vec![&b"Bearer"[..]],
            vec![&b"Bearer   "[..]],
            vec![&b"Bearer t"[..], &b"Bearer u"[..]],
            vec!["Bearer tö".as_bytes()],
            vec![&b"Bearer t\x7f"[..]],
        ] {
            assert!(from_authorization(values.clone()).is_err(), "{values:?}");
        }
        let headers: [(&str, &[u8]); 1] = [("authorization", b"Digest x")];
        let refusal = lift(lookup(&headers), Connection::default()).unwrap_err();
        assert_eq!(refusal.reason(), MALFORMED);
    }

    #[test]
    fn the_connections_certificate_counts_only_without_an_authorization() {
        let certificate = ClientCertificate::new(b"leaf".to_vec(), []);
        let connection = Connection {
            certificate: Some(&certificate),
            ..Connection::default()
        };
        assert_eq!(
            lift(lookup(&[]), connection).unwrap(),
            Some(Credentials::Certificate(certificate.clone()))
        );
        let headers: [(&str, &[u8]); 1] = [("authorization", b"ApiKey k")];
        assert_eq!(
            lift(lookup(&headers), connection).unwrap(),
            Some(Credentials::ApiKey("k".into()))
        );
        assert_eq!(lift(lookup(&[]), Connection::default()).unwrap(), None);
    }

    #[test]
    fn a_trusted_proxy_hides_its_own_certificate_and_an_untrusted_one_is_refused() {
        let proxy_certificate = ClientCertificate::new(b"proxy".to_vec(), []);
        let forwarded = ForwardedClientCertificates::new(
            ForwardedCertificateFormat::Xfcc,
            ["10.0.0.0/8".parse().unwrap()],
        )
        .unwrap();
        let from = |peer: &str| Connection {
            peer: Some(peer.parse().unwrap()),
            certificate: Some(&proxy_certificate),
            forwarded: Some(&forwarded),
        };
        // From the proxy, without a forwarded certificate: nothing, not the proxy's own.
        assert_eq!(lift(lookup(&[]), from("10.0.0.1")).unwrap(), None);
        // From anyone else, the header refuses even a request with a valid token.
        let headers: [(&str, &[u8]); 2] =
            [("authorization", b"Bearer t"), (XFCC_HEADER, b"Cert=x")];
        let refusal = lift(lookup(&headers), from("192.0.2.1")).unwrap_err();
        assert_eq!(refusal.reason(), UNTRUSTED_PROXY);
    }
}
