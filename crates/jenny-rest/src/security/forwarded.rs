//! Client certificates that a proxy in front of the service verified and forwarded in a
//! header (ADR-023).
//!
//! TLS often ends at an ingress or a mesh sidecar, which then forwards the client's
//! certificate in a header: `x-forwarded-client-cert` (XFCC) from Envoy and Istio,
//! `ssl-client-cert` from ingress-nginx. Anyone can send that header, so it means
//! something only from the proxy itself. [`ForwardedClientCertificates`] names the
//! format, the header and the proxies' addresses; `jenny-server` builds one from
//! `server.forwarded_client_cert` and puts it into every request on the API listener,
//! together with the connection's peer address (axum's [`ConnectInfo`]), and
//! [`credentials_from_request`](super::credentials_from_request) does the rest:
//!
//! - From a peer in `trusted_proxies`, the header becomes a
//!   [`Credentials::Certificate`](jenny_core::domain::Credentials::Certificate) whose
//!   [`forwarded_by`](ClientCertificate::forwarded_by) is the proxy, and is authenticated
//!   like a certificate from the server's own TLS handshake. A certificate that peer's
//!   own TLS connection presented (the proxy's) is not used: it names the proxy, not the
//!   caller.
//! - From any other peer, or with no [`ForwardedClientCertificates`] at all (the feature
//!   disabled, where both default header names count), the header fails the request with
//!   401 and a warning naming the peer. It is never ignored.
//! - A header that does not parse fails with 401 too, never as anonymous.
//!
//! With a [`ForwardedClientCertificates`], only its header is looked at: the other
//! default name is neither read nor refused. The peer is the TCP connection's address,
//! never `X-Forwarded-For` or `Forwarded`.
//! The certificate is not verified again here: the proxy did that, against its own CA,
//! so `trusted_proxies` is the security boundary, and a proxy that forwards
//! certificates it did not verify (nginx's `optional_no_ca`) makes them trusted.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::extract::ConnectInfo;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use http::{HeaderMap, HeaderName};
use ipnet::IpNet;
use jenny_core::domain::{AuthenticationError, ClientCertificate};
use serde::Deserialize;
use tracing::warn;

/// The header Envoy and Istio forward a client certificate in.
pub const XFCC_HEADER: &str = "x-forwarded-client-cert";
/// The header ingress-nginx forwards a client certificate in.
pub const NGINX_HEADER: &str = "ssl-client-cert";

/// How a proxy writes the certificate into its header.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ForwardedCertificateFormat {
    /// Envoy's `x-forwarded-client-cert`: one element per hop, separated by commas, each
    /// `Key=value` pairs separated by semicolons. The last hop's `Cert` (the URL-encoded
    /// PEM leaf) is used; `By`, `Hash`, `Chain`, `Subject`, `URI` and `DNS` are not read,
    /// as the certificate itself says all of that.
    #[default]
    Xfcc,
    /// ingress-nginx's `ssl-client-cert`: the URL-encoded PEM leaf
    /// (`$ssl_client_escaped_cert`).
    Nginx,
}

impl ForwardedCertificateFormat {
    /// The header this format arrives in unless configured otherwise.
    pub fn default_header(self) -> HeaderName {
        HeaderName::from_static(match self {
            Self::Xfcc => XFCC_HEADER,
            Self::Nginx => NGINX_HEADER,
        })
    }
}

/// Which proxies may forward client certificates, in which header and format.
///
/// Put one into a request's extensions, with the connection's
/// `ConnectInfo<SocketAddr>`, and [`credentials_from_request`](super::credentials_from_request)
/// reads the header from those proxies and refuses it from everyone else. `jenny-server`
/// does both from `server.forwarded_client_cert`.
///
/// ```
/// use jenny_rest::security::{ForwardedCertificateFormat, ForwardedClientCertificates};
///
/// let forwarded = ForwardedClientCertificates::new(
///     ForwardedCertificateFormat::Xfcc,
///     ["10.0.0.0/8".parse().unwrap()],
/// )
/// .unwrap();
/// assert_eq!(forwarded.header().as_str(), "x-forwarded-client-cert");
/// assert!(forwarded.is_trusted("10.1.2.3".parse().unwrap()));
/// assert!(!forwarded.is_trusted("192.0.2.1".parse().unwrap()));
/// // No proxy at all would refuse every forwarded certificate: a mistake, so an error.
/// assert!(ForwardedClientCertificates::new(ForwardedCertificateFormat::Nginx, []).is_err());
/// ```
#[derive(Clone, Debug)]
pub struct ForwardedClientCertificates(Arc<Settings>);

#[derive(Debug)]
struct Settings {
    format: ForwardedCertificateFormat,
    header: HeaderName,
    trusted_proxies: Vec<IpNet>,
}

/// `trusted_proxies` was empty.
#[derive(Debug, thiserror::Error)]
#[error("forwarded client certificates need at least one trusted proxy")]
pub struct NoTrustedProxies;

impl ForwardedClientCertificates {
    /// Accept `format` in its [default header](ForwardedCertificateFormat::default_header)
    /// from `trusted_proxies`, which must not be empty. An IPv4-mapped IPv6 range
    /// (`::ffff:10.0.0.7/128`) is kept as the IPv4 range it maps, since peers are
    /// compared as IPv4.
    pub fn new(
        format: ForwardedCertificateFormat,
        trusted_proxies: impl IntoIterator<Item = IpNet>,
    ) -> Result<Self, NoTrustedProxies> {
        let trusted_proxies: Vec<IpNet> = trusted_proxies.into_iter().map(unmapped).collect();
        if trusted_proxies.is_empty() {
            return Err(NoTrustedProxies);
        }
        Ok(Self(Arc::new(Settings {
            format,
            header: format.default_header(),
            trusted_proxies,
        })))
    }

    /// Read the certificate from `header` instead of the format's default.
    pub fn with_header(self, header: HeaderName) -> Self {
        Self(Arc::new(Settings {
            format: self.0.format,
            header,
            trusted_proxies: self.0.trusted_proxies.clone(),
        }))
    }

    pub fn format(&self) -> ForwardedCertificateFormat {
        self.0.format
    }

    pub fn header(&self) -> &HeaderName {
        &self.0.header
    }

    pub fn trusted_proxies(&self) -> &[IpNet] {
        &self.0.trusted_proxies
    }

    /// Whether `peer` is one of the trusted proxies. An IPv4 address mapped into IPv6
    /// (`::ffff:10.0.0.1`, how a dual-stack listener sees IPv4 peers) counts as the IPv4
    /// address.
    pub fn is_trusted(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        self.0.trusted_proxies.iter().any(|net| net.contains(&peer))
    }

    /// The certificate in the header's `values`, as `proxy` forwarded it.
    fn parse<'a>(
        &self,
        values: impl Iterator<Item = &'a http::HeaderValue>,
        proxy: IpAddr,
    ) -> Result<ClientCertificate, String> {
        let values = values
            .map(|value| value.to_str().map_err(|_| "not ASCII".to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let pem = match self.0.format {
            // Several XFCC lines are one list, as RFC 9110 joins repeated fields.
            ForwardedCertificateFormat::Xfcc => xfcc_last_cert(&values.join(","))?,
            ForwardedCertificateFormat::Nginx => match values.as_slice() {
                [value] => value.trim().to_string(),
                _ => return Err("more than one header".to_string()),
            },
        };
        let pem = percent_encoding::percent_decode_str(&pem)
            .decode_utf8()
            .map_err(|_| "the URL-encoded certificate is not UTF-8".to_string())?;
        Ok(ClientCertificate::forwarded(
            pem_certificate(&pem)?,
            [],
            proxy.to_canonical(),
        ))
    }
}

/// `net` as IPv4 when it is an IPv4-mapped IPv6 range of at least 96 bits.
fn unmapped(net: IpNet) -> IpNet {
    match net {
        IpNet::V6(v6) if v6.prefix_len() >= 96 => v6
            .addr()
            .to_ipv4_mapped()
            .and_then(|v4| ipnet::Ipv4Net::new(v4, v6.prefix_len() - 96).ok())
            .map_or(net, |v4| IpNet::V4(v4.trunc())),
        net => net,
    }
}

/// Why lifting a forwarded certificate refused the request, with the metric reason.
pub(super) struct Refusal {
    pub(super) reason: &'static str,
    pub(super) error: AuthenticationError,
}

/// What the forwarded-certificate header says about a request.
pub(super) enum Forwarded {
    /// No forwarded header, and the peer is not a trusted proxy.
    Absent,
    /// The peer is a trusted proxy, which forwarded no certificate.
    FromProxy,
    /// The peer is a trusted proxy, which forwarded this certificate.
    Certificate(ClientCertificate),
}

/// Look at the forwarded-certificate header of a request with `headers` and
/// `extensions`, refusing it unless a trusted proxy sent it.
pub(super) fn lift(
    headers: &HeaderMap,
    extensions: &http::Extensions,
) -> Result<Forwarded, Refusal> {
    let settings = extensions.get::<ForwardedClientCertificates>();
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip().to_canonical());
    let Some(settings) = settings else {
        // Disabled: either default header, from anyone, is refused.
        for name in [XFCC_HEADER, NGINX_HEADER] {
            if headers.contains_key(name) {
                return Err(untrusted(
                    name,
                    peer,
                    "forwarded client certificates are disabled",
                ));
            }
        }
        return Ok(Forwarded::Absent);
    };
    let trusted = peer.filter(|peer| settings.is_trusted(*peer));
    let mut values = headers.get_all(settings.header()).iter().peekable();
    match (trusted, values.peek().is_some()) {
        (None, false) => Ok(Forwarded::Absent),
        (None, true) => Err(untrusted(
            settings.header().as_str(),
            peer,
            "the peer is not a trusted proxy",
        )),
        (Some(_), false) => Ok(Forwarded::FromProxy),
        (Some(proxy), true) => match settings.parse(values, proxy) {
            Ok(certificate) => Ok(Forwarded::Certificate(certificate)),
            Err(reason) => Err(Refusal {
                reason: "malformed",
                error: AuthenticationError::unauthenticated(format!(
                    "malformed credentials: the `{}` header: {reason}",
                    settings.header()
                )),
            }),
        },
    }
}

fn untrusted(header: &str, peer: Option<IpAddr>, why: &str) -> Refusal {
    let peer = peer.map_or_else(|| "unknown".to_string(), |peer| peer.to_string());
    warn!(%peer, header, "refused a forwarded client certificate: {why}");
    Refusal {
        reason: "untrusted_proxy",
        error: AuthenticationError::unauthenticated(format!(
            "a `{header}` header is accepted only from a trusted proxy"
        )),
    }
}

/// The `Cert` value of the last element of an XFCC header, still URL-encoded.
fn xfcc_last_cert(header: &str) -> Result<String, String> {
    let elements = split_unquoted(header, ',')?;
    let last = elements
        .last()
        .filter(|element| !element.trim().is_empty())
        .ok_or("no element")?;
    let mut cert = None;
    for pair in split_unquoted(last, ';')? {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("`{}` is not `Key=value`", truncate(pair)))?;
        if key.trim().eq_ignore_ascii_case("cert") {
            if cert.is_some() {
                return Err("more than one `Cert` in the last element".to_string());
            }
            cert = Some(unquote(value.trim())?);
        }
    }
    cert.ok_or_else(|| "the last element has no `Cert`".to_string())
}

/// Split on `separator` outside double quotes; a backslash escapes the next character
/// inside them.
fn split_unquoted(text: &str, separator: char) -> Result<Vec<&str>, String> {
    let (mut parts, mut start, mut quoted, mut escaped) = (Vec::new(), 0, false, false);
    for (at, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            c if c == separator && !quoted => {
                parts.push(&text[start..at]);
                start = at + c.len_utf8();
            }
            _ => {}
        }
    }
    if quoted {
        return Err("an unterminated quoted value".to_string());
    }
    parts.push(&text[start..]);
    Ok(parts)
}

/// A value without its surrounding quotes and escapes.
fn unquote(value: &str) -> Result<String, String> {
    let Some(inner) = value.strip_prefix('"') else {
        return Ok(value.to_string());
    };
    let inner = inner
        .strip_suffix('"')
        .ok_or("an unterminated quoted value")?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        out.push(if c == '\\' {
            chars.next().ok_or("a dangling escape")?
        } else {
            c
        });
    }
    Ok(out)
}

/// The DER of the one PEM `CERTIFICATE` block that `pem` consists of.
fn pem_certificate(pem: &str) -> Result<Vec<u8>, String> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let body = pem
        .trim()
        .strip_prefix(BEGIN)
        .and_then(|rest| rest.strip_suffix(END))
        .filter(|body| !body.contains("-----"))
        .ok_or("not one PEM certificate")?;
    let base64: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let der = BASE64
        .decode(base64)
        .map_err(|_| "the PEM certificate is not base64".to_string())?;
    if der.is_empty() {
        return Err("an empty PEM certificate".to_string());
    }
    Ok(der)
}

/// At most 40 characters of `text`, for an error message about a header.
fn truncate(text: &str) -> &str {
    text.char_indices()
        .nth(40)
        .map_or(text, |(at, _)| &text[..at])
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEM: &str = "-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----\n";

    fn encoded(pem: &str) -> String {
        percent_encoding::utf8_percent_encode(pem, percent_encoding::NON_ALPHANUMERIC).to_string()
    }

    fn settings(format: ForwardedCertificateFormat) -> ForwardedClientCertificates {
        ForwardedClientCertificates::new(
            format,
            [
                "10.0.0.0/8".parse().unwrap(),
                "2001:db8::1/128".parse().unwrap(),
            ],
        )
        .unwrap()
    }

    fn request(
        settings: Option<ForwardedClientCertificates>,
        peer: Option<&str>,
        headers: &[(&str, &str)],
    ) -> (HeaderMap, http::Extensions) {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(HeaderName::try_from(*name).unwrap(), value.parse().unwrap());
        }
        let mut extensions = http::Extensions::new();
        if let Some(settings) = settings {
            extensions.insert(settings);
        }
        if let Some(peer) = peer {
            extensions.insert(ConnectInfo::<SocketAddr>(peer.parse().unwrap()));
        }
        (map, extensions)
    }

    fn lifted(
        settings: Option<ForwardedClientCertificates>,
        peer: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Result<Forwarded, Refusal> {
        let (headers, extensions) = request(settings, peer, headers);
        lift(&headers, &extensions)
    }

    fn certificate(result: Result<Forwarded, Refusal>) -> ClientCertificate {
        match result {
            Ok(Forwarded::Certificate(certificate)) => certificate,
            Ok(_) => panic!("no certificate"),
            Err(refusal) => panic!("refused: {}", refusal.error),
        }
    }

    fn refused(result: Result<Forwarded, Refusal>) -> &'static str {
        match result {
            Err(refusal) => refusal.reason,
            Ok(_) => panic!("not refused"),
        }
    }

    #[test]
    fn xfcc_from_a_trusted_proxy_is_its_last_hops_cert() {
        let xfcc = format!(
            "By=spiffe://a;Hash=00;Cert=\"{}\",By=spiffe://b;Hash=ab;Subject=\"CN=x,O=y;z\";URI=spiffe://c;DNS=d;Cert={}",
            encoded("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----"),
            encoded(PEM),
        );
        let lifted = certificate(lifted(
            Some(settings(ForwardedCertificateFormat::Xfcc)),
            Some("10.1.2.3:4000"),
            &[(XFCC_HEADER, &xfcc)],
        ));
        assert_eq!(lifted.leaf(), &[0x30, 0x03, 0x02, 0x01, 0x01]);
        assert_eq!(lifted.forwarded_by(), Some("10.1.2.3".parse().unwrap()));
    }

    #[test]
    fn xfcc_split_over_lines_is_one_list_and_quoted_certs_unquote() {
        let first = format!(
            "Cert={}",
            encoded("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----")
        );
        let last = format!("By=x;Cert=\"{}\"", encoded(PEM));
        let lifted = certificate(lifted(
            Some(settings(ForwardedCertificateFormat::Xfcc)),
            Some("[::ffff:10.0.0.9]:1"),
            &[(XFCC_HEADER, &first), (XFCC_HEADER, &last)],
        ));
        assert_eq!(lifted.leaf(), &[0x30, 0x03, 0x02, 0x01, 0x01]);
        // The IPv4-mapped peer is recorded as IPv4.
        assert_eq!(lifted.forwarded_by(), Some("10.0.0.9".parse().unwrap()));
    }

    #[test]
    fn nginx_from_a_trusted_proxy_is_the_url_encoded_pem() {
        let lifted = certificate(lifted(
            Some(settings(ForwardedCertificateFormat::Nginx)),
            Some("[2001:db8::1]:443"),
            &[(NGINX_HEADER, &encoded(PEM))],
        ));
        assert_eq!(lifted.leaf(), &[0x30, 0x03, 0x02, 0x01, 0x01]);
    }

    #[test]
    fn a_configured_header_replaces_the_default() {
        let settings = settings(ForwardedCertificateFormat::Nginx)
            .with_header(HeaderName::from_static("x-client-cert"));
        let pem = encoded(PEM);
        certificate(lifted(
            Some(settings.clone()),
            Some("10.0.0.1:1"),
            &[("x-client-cert", &pem)],
        ));
        assert!(matches!(
            lifted(Some(settings), Some("10.0.0.1:1"), &[(NGINX_HEADER, &pem)]),
            Ok(Forwarded::FromProxy)
        ));
    }

    #[test]
    fn the_header_from_an_untrusted_peer_or_while_disabled_is_refused() {
        let pem = encoded(PEM);
        let xfcc = format!("Cert={pem}");
        for (settings, peer, header, value) in [
            (
                Some(settings(ForwardedCertificateFormat::Xfcc)),
                Some("192.0.2.1:1"),
                XFCC_HEADER,
                &xfcc,
            ),
            (
                Some(settings(ForwardedCertificateFormat::Xfcc)),
                None,
                XFCC_HEADER,
                &xfcc,
            ),
            (
                Some(settings(ForwardedCertificateFormat::Nginx)),
                Some("[2001:db8::2]:1"),
                NGINX_HEADER,
                &pem,
            ),
            (None, Some("10.0.0.1:1"), XFCC_HEADER, &xfcc),
            (None, Some("10.0.0.1:1"), NGINX_HEADER, &pem),
            (None, None, NGINX_HEADER, &pem),
        ] {
            assert_eq!(
                refused(lifted(settings, peer, &[(header, value)])),
                "untrusted_proxy",
                "{header} from {peer:?}"
            );
        }
    }

    #[test]
    fn x_forwarded_for_does_not_make_a_peer_trusted() {
        let xfcc = format!("Cert={}", encoded(PEM));
        assert_eq!(
            refused(lifted(
                Some(settings(ForwardedCertificateFormat::Xfcc)),
                Some("192.0.2.1:1"),
                &[
                    (XFCC_HEADER, &xfcc),
                    ("x-forwarded-for", "10.0.0.1"),
                    ("forwarded", "for=10.0.0.1"),
                ],
            )),
            "untrusted_proxy"
        );
    }

    #[test]
    fn malformed_headers_are_refused_as_malformed() {
        let pem = encoded(PEM);
        let xfcc = [
            String::new(),
            "By=x;Hash=y".to_string(),
            format!("Cert={pem},"),
            format!("Cert={pem};Cert={pem}"),
            format!("Cert=\"{pem}"),
            format!("Cert{pem}"),
            "Cert=not-pem".to_string(),
            format!(
                "Cert={}",
                encoded("-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----")
            ),
            format!(
                "Cert={}",
                encoded("-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----")
            ),
            format!("Cert={}", encoded(&format!("{PEM}{PEM}"))),
            "Cert=%FF%FE".to_string(),
        ];
        for value in &xfcc {
            assert_eq!(
                refused(lifted(
                    Some(settings(ForwardedCertificateFormat::Xfcc)),
                    Some("10.0.0.1:1"),
                    &[(XFCC_HEADER, value)],
                )),
                "malformed",
                "`{value}`"
            );
        }
        assert_eq!(
            refused(lifted(
                Some(settings(ForwardedCertificateFormat::Nginx)),
                Some("10.0.0.1:1"),
                &[(NGINX_HEADER, &pem), (NGINX_HEADER, &pem)],
            )),
            "malformed"
        );
    }

    #[test]
    fn without_the_header_nothing_is_forwarded() {
        assert!(matches!(
            lifted(None, Some("10.0.0.1:1"), &[]),
            Ok(Forwarded::Absent)
        ));
        assert!(matches!(
            lifted(
                Some(settings(ForwardedCertificateFormat::Xfcc)),
                Some("192.0.2.1:1"),
                &[]
            ),
            Ok(Forwarded::Absent)
        ));
        assert!(matches!(
            lifted(
                Some(settings(ForwardedCertificateFormat::Xfcc)),
                Some("10.0.0.1:1"),
                &[]
            ),
            Ok(Forwarded::FromProxy)
        ));
    }

    #[test]
    fn an_ipv4_mapped_trusted_range_matches_ipv4_peers() {
        let settings = ForwardedClientCertificates::new(
            ForwardedCertificateFormat::Xfcc,
            [
                "::ffff:10.0.0.7/128".parse().unwrap(),
                "::ffff:192.168.0.0/112".parse().unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(
            settings.trusted_proxies(),
            [
                "10.0.0.7/32".parse::<IpNet>().unwrap(),
                "192.168.0.0/16".parse().unwrap()
            ]
        );
        for peer in ["10.0.0.7", "::ffff:10.0.0.7", "192.168.3.4"] {
            assert!(settings.is_trusted(peer.parse().unwrap()), "{peer}");
        }
        assert!(!settings.is_trusted("10.0.0.8".parse().unwrap()));
    }

    #[test]
    fn quoted_values_split_and_unquote() {
        assert_eq!(
            split_unquoted(r#"a="x,\"y",b"#, ',').unwrap(),
            [r#"a="x,\"y""#, "b"]
        );
        assert_eq!(unquote(r#""x,\"y""#).unwrap(), r#"x,"y"#);
        assert!(unquote(r#""x\"#).is_err());
    }
}
