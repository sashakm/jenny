//! Lifting credentials off a request ([`credentials::lift`](crate::credentials::lift),
//! ADR-023): the `Authorization` header, a certificate a trusted proxy forwarded in an
//! XFCC or nginx header, and the connection's own certificate.
//!
//! Both targets drive [`lift`] itself, with a lookup that matches header names
//! case-insensitively, as `http`'s `HeaderMap` and gRPC metadata do. The outcome is
//! predicted from the module's documented rules, by code of the target's own.

use std::net::IpAddr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ipnet::IpNet;

use crate::credentials::{
    Connection, ForwardedCertificateFormat, ForwardedClientCertificates, MALFORMED, NGINX_HEADER,
    Refusal, UNTRUSTED_PROXY, XFCC_HEADER, lift,
};
use crate::domain::{AuthenticationError, ClientCertificate, Credentials};

/// What the listener of the request was told to accept forwarded certificates from.
#[derive(Clone, Debug)]
pub struct Forwarding {
    pub format: ForwardedCertificateFormat,
    /// A header name of the operator's instead of the format's default, as configured
    /// (any case).
    pub header: Option<String>,
    pub trusted_proxies: Vec<IpNet>,
}

impl Forwarding {
    fn settings(&self) -> Option<ForwardedClientCertificates> {
        let settings =
            ForwardedClientCertificates::new(self.format, self.trusted_proxies.clone()).ok()?;
        Some(match &self.header {
            Some(header) => settings.with_header(header),
            None => settings,
        })
    }

    /// The header it reads, by its documentation: the configured one in lowercase, else
    /// the format's default.
    fn header(&self) -> String {
        match &self.header {
            Some(header) => header.to_ascii_lowercase(),
            None => match self.format {
                ForwardedCertificateFormat::Xfcc => XFCC_HEADER.to_string(),
                ForwardedCertificateFormat::Nginx => NGINX_HEADER.to_string(),
            },
        }
    }

    /// Whether `peer` is a trusted proxy: an IPv4-mapped IPv6 peer counts as IPv4, and
    /// so does an IPv4-mapped range of at least 96 bits.
    fn trusts(&self, peer: IpAddr) -> bool {
        let peer = canonical(peer);
        self.trusted_proxies.iter().any(|net| match net {
            IpNet::V6(v6) if v6.prefix_len() >= 96 && v6.addr().to_ipv4_mapped().is_some() => {
                let v4 = v6.addr().to_ipv4_mapped().expect("mapped");
                ipnet::Ipv4Net::new(v4, v6.prefix_len() - 96)
                    .is_ok_and(|v4| IpNet::V4(v4.trunc()).contains(&peer))
            }
            net => net.contains(&peer),
        })
    }
}

fn canonical(peer: IpAddr) -> IpAddr {
    match peer {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(peer, IpAddr::V4),
        v4 => v4,
    }
}

/// A request with `headers` (any name casing, several values, any bytes) from `peer`,
/// over a connection that verified `certificate` (DER) or none, on a listener that
/// accepts forwarded certificates as `forwarding` says, or not at all:
///
/// - never a panic; a refusal is `401` with reason [`MALFORMED`] or [`UNTRUSTED_PROXY`];
/// - a forwarded-certificate header from a peer outside the trusted proxies, or either
///   default header without forwarding, is refused as [`UNTRUSTED_PROXY`], whatever else
///   the request carries;
/// - from a trusted proxy the connection's own certificate is never the answer, and a
///   forwarded one names the proxy ([`forwarded_by`](ClientCertificate::forwarded_by));
/// - one `Authorization` value `<Bearer|ApiKey> <secret>` (any case, surrounding spaces)
///   wins over every certificate; any other `Authorization` is [`MALFORMED`], never a
///   fallback;
/// - otherwise the forwarded certificate, else nothing from a trusted proxy, else the
///   connection's certificate.
pub fn lift_credentials(
    headers: &[(String, Vec<u8>)],
    peer: Option<IpAddr>,
    certificate: Option<&[u8]>,
    forwarding: Option<&Forwarding>,
) {
    // A listener without a trusted proxy is a configuration `new` refuses.
    let settings = match forwarding {
        None => None,
        Some(forwarding) => match forwarding.settings() {
            Some(settings) => Some(settings),
            None => return,
        },
    };
    let own = certificate.map(|der| ClientCertificate::new(der.to_vec(), []));
    let values = |name: &str| -> Vec<&[u8]> {
        headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
            .collect()
    };
    let result = lift(
        values,
        Connection {
            peer,
            certificate: own.as_ref(),
            forwarded: settings.as_ref(),
        },
    );
    if let Err(refusal) = &result {
        assert_documented(refusal);
    }

    let present = |name: &str| !values(name).is_empty();
    let trusted = forwarding.and_then(|f| peer.filter(|peer| f.trusts(*peer)));
    let forwarded_header = forwarding.map(|f| f.header());

    // 1. A forwarded-certificate header from anyone but a trusted proxy.
    let untrusted = match (forwarding, &forwarded_header) {
        (None, _) => present(XFCC_HEADER) || present(NGINX_HEADER),
        (Some(_), Some(header)) => present(header) && trusted.is_none(),
        (Some(_), None) => unreachable!("a forwarding has a header"),
    };
    if untrusted {
        let refusal = result.expect_err("an untrusted forwarded certificate was accepted");
        assert_eq!(refusal.reason(), UNTRUSTED_PROXY, "{refusal}");
        return;
    }
    if let Ok(Some(Credentials::Certificate(lifted))) = &result
        && trusted.is_some()
    {
        assert_ne!(
            lifted.forwarded_by(),
            None,
            "a trusted proxy's own certificate was used"
        );
    }
    let forwarded_present = forwarded_header.as_deref().is_some_and(present);

    // 2. A forwarded header from a trusted proxy that does not parse fails first; one
    //    that does may still lose to the Authorization header.
    let result = match result {
        Err(refusal) if refusal.reason() == MALFORMED && forwarded_present => {
            // Then the forwarded header alone, with nothing else, is malformed too, or
            // the Authorization header is.
            let header = forwarded_header.as_deref().expect("a forwarded header");
            let alone = lift(
                |name: &str| {
                    if name.eq_ignore_ascii_case(header) {
                        values(header)
                    } else {
                        Vec::new()
                    }
                },
                Connection {
                    peer,
                    certificate: own.as_ref(),
                    forwarded: settings.as_ref(),
                },
            );
            let authorization = values("authorization");
            assert!(
                alone.as_ref().is_err_and(|r| r.reason() == MALFORMED)
                    || (!authorization.is_empty()
                        && authorization_credentials(&authorization).is_none()),
                "refused as malformed, but the forwarded header alone gives {alone:?} \
                 and Authorization is {authorization:?}"
            );
            return;
        }
        result => result,
    };

    // 3. Authorization.
    let authorization = values("authorization");
    if !authorization.is_empty() {
        match (authorization_credentials(&authorization), result) {
            (Some(expected), Ok(Some(lifted))) => assert_eq!(lifted, expected),
            (None, Err(refusal)) => assert_eq!(refusal.reason(), MALFORMED, "{refusal}"),
            (expected, result) => {
                panic!("Authorization {authorization:?}: expected {expected:?}, got {result:?}")
            }
        }
        return;
    }

    // 4. The forwarded certificate, else nothing from a proxy, else the connection's.
    let lifted = result.unwrap_or_else(|refusal| panic!("refused: {refusal}"));
    match (trusted, forwarded_present) {
        (Some(proxy), true) => match lifted {
            Some(Credentials::Certificate(certificate)) => {
                assert_eq!(certificate.forwarded_by(), Some(canonical(proxy)));
                assert!(certificate.intermediates().is_empty());
                assert!(!certificate.leaf().is_empty(), "an empty certificate");
            }
            other => panic!("a trusted proxy's certificate was lifted as {other:?}"),
        },
        (Some(_), false) => assert_eq!(lifted, None, "a trusted proxy's own certificate"),
        (None, _) => assert_eq!(lifted, own.map(Credentials::Certificate)),
    }
}

/// The certificate forwarded in `values` of the forwarding's header by a trusted proxy,
/// with no other credentials:
///
/// - never a panic; a refusal is [`MALFORMED`];
/// - a certificate is exactly what one PEM `CERTIFICATE` block in the header encodes:
///   its base64 body, whitespace aside, is in the header once the header's quotes,
///   escapes and URL-encoding are undone, between the block's markers;
/// - with `expected` (the strategy built the header around a known certificate), the
///   certificate is that one, or with `None` the header is refused.
pub fn forwarded_certificate(
    format: ForwardedCertificateFormat,
    values: &[Vec<u8>],
    expected: Option<Option<&[u8]>>,
) {
    let proxy: IpAddr = "10.0.0.7".parse().expect("an address");
    let forwarding = Forwarding {
        format,
        header: None,
        trusted_proxies: vec!["10.0.0.0/8".parse().expect("a network")],
    };
    let settings = forwarding.settings().expect("one trusted proxy");
    let header = forwarding.header();
    let lookup = |name: &str| -> Vec<&[u8]> {
        if name == header {
            values.iter().map(Vec::as_slice).collect()
        } else {
            Vec::new()
        }
    };
    let result = lift(
        lookup,
        Connection {
            peer: Some(proxy),
            certificate: None,
            forwarded: Some(&settings),
        },
    );
    let lifted = match result {
        Ok(Some(Credentials::Certificate(certificate))) => {
            assert_eq!(certificate.forwarded_by(), Some(proxy));
            Some(certificate.leaf().to_vec())
        }
        Ok(None) if values.is_empty() => None,
        Ok(other) => panic!("a forwarded header lifted {other:?}"),
        Err(refusal) => {
            assert_eq!(refusal.reason(), MALFORMED, "{refusal}");
            None
        }
    };
    if let Some(der) = &lifted {
        assert!(!der.is_empty(), "an empty certificate");
        let text: Vec<u8> = values.join(&b","[..]);
        assert!(
            undone(&text).contains(&format!(
                "-----BEGINCERTIFICATE-----{}-----ENDCERTIFICATE-----",
                BASE64.encode(der)
            )),
            "a certificate that is no PEM block of the header"
        );
    }
    if let Some(expected) = expected {
        assert_eq!(lifted.as_deref(), expected, "{values:?}");
    }
}

/// `header` with its quotes and escapes dropped, URL-decoded, without whitespace: what
/// any PEM block in it reads as, whatever quoting the proxy used.
fn undone(header: &[u8]) -> String {
    let unquoted: Vec<u8> = header
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'"' | b'\\'))
        .collect();
    percent_encoding::percent_decode(&unquoted)
        .decode_utf8_lossy()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// The credentials one `Authorization` value names by the documented rule, or `None`
/// when it is unusable.
fn authorization_credentials(values: &[&[u8]]) -> Option<Credentials> {
    let [value] = values else { return None };
    if !value.iter().all(|&b| b == b'\t' || (32..127).contains(&b)) {
        return None;
    }
    let value = std::str::from_utf8(value).ok()?.trim();
    let (scheme, secret) = value.split_once(' ')?;
    let secret = secret.trim();
    if secret.is_empty() {
        return None;
    }
    if scheme.eq_ignore_ascii_case("bearer") {
        Some(Credentials::JsonWebToken(secret.to_string()))
    } else if scheme.eq_ignore_ascii_case("apikey") {
        Some(Credentials::ApiKey(secret.to_string()))
    } else {
        None
    }
}

#[track_caller]
fn assert_documented(refusal: &Refusal) {
    assert!(
        [MALFORMED, UNTRUSTED_PROXY].contains(&refusal.reason()),
        "an undocumented refusal reason `{}`",
        refusal.reason()
    );
    assert!(
        matches!(refusal.error(), AuthenticationError::Unauthenticated(_)),
        "refused with {:?}, not as unauthenticated",
        refusal.error()
    );
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// A short DER-ish certificate: any non-empty bytes, which the PEM parser carries
    /// without reading them.
    fn der() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(any::<u8>(), 1..40)
    }

    fn pem(der: &[u8], line: usize) -> String {
        let body = BASE64.encode(der);
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(line.max(1))
            .map(|chunk| std::str::from_utf8(chunk).expect("base64 is ASCII"))
            .collect();
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            lines.join("\n")
        )
    }

    /// `pem` URL-encoded as a proxy might: everything but letters and digits, only what
    /// must be, or with newlines as `%0A` and the rest raw.
    fn encode(pem: &str, how: u8) -> String {
        use percent_encoding::{AsciiSet, CONTROLS, NON_ALPHANUMERIC, utf8_percent_encode};
        const MUST: &AsciiSet = &CONTROLS
            .add(b' ')
            .add(b'"')
            .add(b',')
            .add(b';')
            .add(b'=')
            .add(b'%')
            .add(b'+');
        match how % 3 {
            0 => utf8_percent_encode(pem, NON_ALPHANUMERIC).to_string(),
            1 => utf8_percent_encode(pem, MUST).to_string(),
            _ => pem.replace('\n', "%0A").replace(' ', "%20"),
        }
    }

    /// A `Key=value` pair of an XFCC element, quoted or not.
    fn pair(key: &str, value: &str, quoted: bool) -> String {
        if quoted {
            format!(
                "{key}=\"{}\"",
                value.replace('\\', "\\\\").replace('"', "\\\"")
            )
        } else {
            format!("{key}={value}")
        }
    }

    /// Values that are not certificates but look like XFCC: separators inside quotes,
    /// escapes, keys close to `Cert`.
    fn noise() -> impl Strategy<Value = String> {
        prop::sample::select(vec![
            "By=spiffe://a/b",
            "Hash=00ff",
            "Subject=\"CN=x,O=y;z\"",
            "URI=spiffe://c",
            "DNS=d",
            "Chain=\"a\\\"b\"",
            "Certificate=x",
            "Cert_=y",
            "",
        ])
        .prop_map(str::to_string)
    }

    /// An XFCC header around a known certificate, and what it must lift: earlier hops
    /// with certificates of their own, extra pairs, quoting, line splits, and a last
    /// hop with zero, one or two `Cert`s.
    fn xfcc() -> impl Strategy<Value = (Vec<Vec<u8>>, Option<Vec<u8>>)> {
        (
            der(),
            der(),
            1usize..80,
            any::<u8>(),
            any::<bool>(),
            prop::sample::select(vec!["Cert", "cert", "CERT", " Cert "]),
            prop::collection::vec(noise(), 0..3),
            0usize..3,
            0usize..3,
            any::<bool>(),
        )
            .prop_map(
                |(der, earlier, line, how, quoted, key, extra, hops, certs, split)| {
                    let cert = encode(&pem(&der, line), how);
                    let other = encode(&pem(&earlier, 64), how);
                    let mut last: Vec<String> = extra.clone();
                    for _ in 0..certs {
                        last.push(pair(key, &cert, quoted));
                    }
                    last.reverse();
                    let mut elements: Vec<String> = (0..hops)
                        .map(|_| format!("By=x;{}", pair("Cert", &other, !quoted)))
                        .collect();
                    elements.push(last.join(";"));
                    let values = if split {
                        // Several header lines are one list.
                        elements.iter().map(|e| e.as_bytes().to_vec()).collect()
                    } else {
                        vec![elements.join(",").into_bytes()]
                    };
                    let expected = (certs == 1).then_some(der);
                    (values, expected)
                },
            )
    }

    /// An nginx header: the URL-encoded PEM leaf, with surrounding spaces.
    fn nginx() -> impl Strategy<Value = (Vec<Vec<u8>>, Option<Vec<u8>>)> {
        (der(), 1usize..80, any::<u8>(), any::<bool>()).prop_map(|(der, line, how, padded)| {
            let encoded = encode(&pem(&der, line), how);
            let value = if padded {
                format!("  {encoded} ")
            } else {
                encoded
            };
            (vec![value.into_bytes()], Some(der))
        })
    }

    /// A header with one byte of a well-formed one changed, or arbitrary values.
    fn mutated(
        well_formed: impl Strategy<Value = (Vec<Vec<u8>>, Option<Vec<u8>>)>,
    ) -> impl Strategy<Value = Vec<Vec<u8>>> {
        prop_oneof![
            (well_formed, any::<prop::sample::Index>(), any::<u8>()).prop_map(
                |((mut values, _), at, byte)| {
                    let value = &mut values[0];
                    if !value.is_empty() {
                        let i = at.index(value.len());
                        value[i] = byte;
                    }
                    values
                }
            ),
            prop::collection::vec(
                prop_oneof![
                    prop::collection::vec(any::<u8>(), 0..40),
                    "[Cert=\";,\\\\%0-9A-F -]{0,40}".prop_map(String::into_bytes),
                ],
                0..3
            ),
        ]
    }

    fn net() -> impl Strategy<Value = IpNet> {
        prop::sample::select(vec![
            "10.0.0.0/8",
            "192.0.2.7/32",
            "2001:db8::/64",
            "::ffff:10.0.0.7/128",
            "0.0.0.0/0",
        ])
        .prop_map(|net| net.parse().expect("a network"))
    }

    fn peer() -> impl Strategy<Value = Option<IpAddr>> {
        prop_oneof![
            1 => Just(None),
            4 => prop::sample::select(vec![
                "10.0.0.7",
                "10.255.0.1",
                "192.0.2.7",
                "192.0.2.8",
                "::ffff:10.0.0.7",
                "::ffff:192.0.2.9",
                "2001:db8::1",
                "2001:db8:1::1",
                "127.0.0.1",
            ])
            .prop_map(|peer| Some(peer.parse().expect("an address"))),
        ]
    }

    fn forwarding() -> impl Strategy<Value = Option<Forwarding>> {
        let format = prop::sample::select(vec![
            ForwardedCertificateFormat::Xfcc,
            ForwardedCertificateFormat::Nginx,
        ]);
        let header = prop_oneof![
            3 => Just(None),
            1 => prop::sample::select(vec!["X-Client-Cert", "ssl-client-cert", "X-FORWARDED-CLIENT-CERT"])
                .prop_map(|h| Some(h.to_string())),
        ];
        prop_oneof![
            1 => Just(None),
            3 => (format, header, prop::collection::vec(net(), 0..3)).prop_map(
                |(format, header, trusted_proxies)| Some(Forwarding { format, header, trusted_proxies })
            ),
        ]
    }

    /// Header names in any case: the ones `lift` reads, and others.
    fn name() -> impl Strategy<Value = String> {
        let name = prop::sample::select(vec![
            "authorization",
            "Authorization",
            "AUTHORIZATION",
            "x-forwarded-client-cert",
            "X-Forwarded-Client-Cert",
            "ssl-client-cert",
            "SSL-Client-Cert",
            "x-client-cert",
            "cookie",
        ]);
        prop_oneof![9 => name.prop_map(str::to_string), 1 => "[a-zA-Z-]{1,8}"]
    }

    fn value() -> impl Strategy<Value = Vec<u8>> {
        let authorization = (
            prop::sample::select(vec![
                "Bearer", "bearer", "BEARER", "ApiKey", "apikey", "Basic", "Digest", "",
            ]),
            prop::sample::select(vec!["", " ", "  ", "\t"]),
            "[a-zA-Z0-9._~+/=-]{0,12}",
            prop::sample::select(vec!["", " ", "\t"]),
        )
            .prop_map(|(scheme, gap, secret, tail)| {
                format!("{scheme}{gap}{secret}{tail}").into_bytes()
            });
        let xfcc = xfcc().prop_map(|(values, _)| values.concat());
        prop_oneof![
            4 => authorization,
            2 => xfcc,
            1 => prop::collection::vec(any::<u8>(), 0..24),
            1 => "Bearer [ -~\u{80}-\u{ff}]{1,8}".prop_map(String::into_bytes),
        ]
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(512))]

        #[test]
        fn lift_follows_its_rules_for_any_request(
            headers in prop::collection::vec((name(), value()), 0..5),
            peer in peer(),
            certificate in prop::option::of(der()),
            forwarding in forwarding(),
        ) {
            lift_credentials(&headers, peer, certificate.as_deref(), forwarding.as_ref());
        }

        #[test]
        fn a_well_formed_xfcc_header_lifts_its_last_hops_cert((values, expected) in xfcc()) {
            forwarded_certificate(
                ForwardedCertificateFormat::Xfcc,
                &values,
                Some(expected.as_deref()),
            );
        }

        #[test]
        fn a_well_formed_nginx_header_lifts_its_certificate((values, expected) in nginx()) {
            forwarded_certificate(
                ForwardedCertificateFormat::Nginx,
                &values,
                Some(expected.as_deref()),
            );
        }

        #[test]
        fn any_xfcc_header_lifts_only_a_pem_block_of_its_own(values in mutated(xfcc())) {
            forwarded_certificate(ForwardedCertificateFormat::Xfcc, &values, None);
        }

        #[test]
        fn any_nginx_header_lifts_only_a_pem_block_of_its_own(values in mutated(nginx())) {
            forwarded_certificate(ForwardedCertificateFormat::Nginx, &values, None);
        }
    }

    #[test]
    fn the_targets_hold_for_the_documented_cases() {
        let pem = "-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----\n";
        let encoded = encode(pem, 0);
        forwarded_certificate(
            ForwardedCertificateFormat::Xfcc,
            &[format!("By=a;Cert=\"{encoded}\";Subject=\"CN=x,y\"").into_bytes()],
            Some(Some(&[0x30, 0x03, 0x02, 0x01, 0x01])),
        );
        forwarded_certificate(
            ForwardedCertificateFormat::Xfcc,
            &[format!("Cert={encoded},By=b").into_bytes()],
            Some(None),
        );
        forwarded_certificate(
            ForwardedCertificateFormat::Nginx,
            &[encoded.clone().into_bytes(), encoded.into_bytes()],
            Some(None),
        );

        let forwarding = Forwarding {
            format: ForwardedCertificateFormat::Xfcc,
            header: None,
            trusted_proxies: vec!["10.0.0.0/8".parse().unwrap()],
        };
        let header = |name: &str, value: &str| (name.to_string(), value.as_bytes().to_vec());
        for peer in ["10.0.0.7", "192.0.2.1", "::ffff:10.0.0.7"] {
            for headers in [
                vec![],
                vec![header("Authorization", "Bearer t")],
                vec![header("X-Forwarded-Client-Cert", "Cert=x")],
                vec![
                    header("authorization", "ApiKey k"),
                    header("ssl-client-cert", "x"),
                ],
            ] {
                lift_credentials(
                    &headers,
                    Some(peer.parse().unwrap()),
                    Some(b"own"),
                    Some(&forwarding),
                );
                lift_credentials(&headers, Some(peer.parse().unwrap()), Some(b"own"), None);
            }
        }
    }

    #[test]
    fn the_oracle_reads_the_authorization_rule() {
        let read = |value: &str| authorization_credentials(&[value.as_bytes()]);
        assert_eq!(
            read("bearer  t "),
            Some(Credentials::JsonWebToken("t".into()))
        );
        assert_eq!(read(" APIKEY k"), Some(Credentials::ApiKey("k".into())));
        assert_eq!(read("Bearer"), None);
        assert_eq!(read("Basic x"), None);
        assert_eq!(authorization_credentials(&[b"Bearer a", b"Bearer b"]), None);
    }
}
