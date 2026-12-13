//! Client certificates as credentials ([`CertificateAuthConfig::principal`], ADR-023):
//! the principal a verified chain's leaf names, a machine certificate or, when a
//! listed CA issued it, the user a resolver names.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use jenny_core::domain::{ClientCertificate, CredentialKind, DomainError, PrincipalKind};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, SanType, SerialNumber,
};

use super::{block_on, now};
use crate::authentication::certificate::{
    CertificateAuthConfig, CertificateError, CertificateFields, CertificateUser, CertificateUsers,
    PrincipalIdField,
};

/// The two CAs: one listed as issuing users' certificates, one issuing machines'.
struct Authorities {
    users: Issuer<'static, KeyPair>,
    users_der: Vec<u8>,
    machines: Issuer<'static, KeyPair>,
    /// The key every leaf is issued for.
    leaf: KeyPair,
}

fn authorities() -> &'static Authorities {
    static AUTHORITIES: LazyLock<Authorities> = LazyLock::new(|| {
        let ca = |name: &str| {
            let key = KeyPair::generate().expect("a CA key");
            let mut params = CertificateParams::default();
            params.distinguished_name = DistinguishedName::new();
            params.distinguished_name.push(DnType::CommonName, name);
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let der = params.self_signed(&key).expect("a CA").der().to_vec();
            (Issuer::new(params, key), der)
        };
        let (users, users_der) = ca("People CA");
        let (machines, _) = ca("Machines CA");
        Authorities {
            users,
            users_der,
            machines,
            leaf: KeyPair::generate().expect("a leaf key"),
        }
    });
    &AUTHORITIES
}

/// What a leaf certificate says.
#[derive(Clone, Debug)]
pub struct Leaf {
    pub common_name: Option<String>,
    pub uris: Vec<String>,
    pub dns: Vec<String>,
    pub emails: Vec<String>,
    pub serial: Vec<u8>,
    /// The validity period, as years from now (negative: past).
    pub not_before_years: i32,
    pub not_after_years: i32,
    /// Issued by the listed users' CA rather than the machines' one.
    pub by_users_ca: bool,
    /// Its extended key usages: none at all when empty.
    pub usages: Vec<ExtendedKeyUsagePurpose>,
    /// Its basic constraints: none, `CA:FALSE`, or `CA:TRUE`.
    pub basic: Basic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basic {
    Absent,
    NotCa,
    Ca,
}

impl Leaf {
    /// Whether webpki takes it as an end entity for client authentication, by its
    /// documented rules: no `CA:TRUE`, and no extended key usage, or one that lists
    /// `clientAuth`.
    fn for_clients(&self) -> bool {
        self.basic != Basic::Ca
            && (self.usages.is_empty()
                || self.usages.contains(&ExtendedKeyUsagePurpose::ClientAuth))
    }

    /// The years its validity starts and ends in, on 1 January, around this one.
    fn years(&self) -> (i32, i32) {
        let year = 1970 + (now() / 31_557_600) as i32;
        (year + self.not_before_years, year + self.not_after_years)
    }

    /// The validity period in seconds since the Unix epoch.
    fn validity(&self) -> (u64, u64) {
        let (from, to) = self.years();
        let seconds = |year| rcgen::date_time_ymd(year, 1, 1).unix_timestamp() as u64;
        (seconds(from), seconds(to))
    }
}

/// The resolver: a user's certificate whose common name starts with `p` is the user
/// `person-<CN>`; any other is no one's. Says whether it was asked.
struct Directory(AtomicBool);

#[async_trait]
impl CertificateUsers for Directory {
    async fn user(
        &self,
        fields: &CertificateFields,
        _: &ClientCertificate,
    ) -> Result<Option<CertificateUser>, DomainError> {
        self.0.store(true, Ordering::SeqCst);
        Ok(fields
            .common_name
            .as_deref()
            .filter(|cn| cn.starts_with('p'))
            .map(|cn| CertificateUser::new(format!("person-{cn}"))))
    }
}

/// The DER of `leaf`, or `None` when `rcgen` will not issue it (a name it cannot
/// encode).
pub fn issue(leaf: &Leaf) -> Option<Vec<u8>> {
    let authorities = authorities();
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    if let Some(cn) = &leaf.common_name {
        params
            .distinguished_name
            .push(DnType::CommonName, cn.as_str());
    }
    let mut sans = Vec::new();
    for uri in &leaf.uris {
        sans.push(SanType::URI(uri.as_str().try_into().ok()?));
    }
    for dns in &leaf.dns {
        sans.push(SanType::DnsName(dns.as_str().try_into().ok()?));
    }
    for email in &leaf.emails {
        sans.push(SanType::Rfc822Name(email.as_str().try_into().ok()?));
    }
    params.subject_alt_names = sans;
    params.serial_number = Some(SerialNumber::from_slice(&leaf.serial));
    params.extended_key_usages = leaf.usages.clone();
    params.is_ca = match leaf.basic {
        Basic::Absent => IsCa::NoCa,
        Basic::NotCa => IsCa::ExplicitNoCa,
        Basic::Ca => IsCa::Ca(BasicConstraints::Unconstrained),
    };
    let (from, to) = leaf.years();
    params.not_before = rcgen::date_time_ymd(from, 1, 1);
    params.not_after = rcgen::date_time_ymd(to, 1, 1);
    let issuer = if leaf.by_users_ca {
        &authorities.users
    } else {
        &authorities.machines
    };
    Some(
        params
            .signed_by(&authorities.leaf, issuer)
            .ok()?
            .der()
            .to_vec(),
    )
}

/// `der` (issued from `leaf`, or `None` for bytes of unknown origin) presented as a
/// client certificate, directly or forwarded by `proxy`, to a configuration that names
/// machines by `field` and lists the users' CA, with a resolver:
///
/// - never a panic;
/// - a certificate outside its validity period is refused as expired;
/// - one that verifies against the users' CA for client authentication (its extensions
///   allow it) is the user the resolver names, or refused: never a machine certificate.
///   One that does not, whoever issued it, is never a user, and the resolver is never
///   asked about it;
/// - a machine certificate's id is the value `field` names, by its documentation (the
///   first URI SAN, else the common name, for the default), or it is refused: never
///   another field;
/// - the attributes are the certificate's: its SANs in order, its serial in hex, its
///   validity, the proxy that forwarded it.
pub fn certificate(
    der: &[u8],
    leaf: Option<&Leaf>,
    field: PrincipalIdField,
    proxy: Option<IpAddr>,
) {
    let authorities = authorities();
    let directory = Arc::new(Directory(AtomicBool::new(false)));
    let config = CertificateAuthConfig::default()
        .with_principal_id(field)
        .with_user_issuer(authorities.users_der.clone())
        .expect("a CA")
        .with_users(directory.clone());
    let certificate = match proxy {
        Some(proxy) => ClientCertificate::forwarded(der.to_vec(), [], proxy),
        None => ClientCertificate::new(der.to_vec(), []),
    };
    let result = block_on(config.principal(&certificate));
    let asked = directory.0.load(Ordering::SeqCst);

    if let Ok(principal) = &result {
        assert_ne!(principal.kind(), PrincipalKind::System);
        let credential = principal.credential().expect("a credential");
        assert_eq!(credential.kind(), CredentialKind::Certificate);
        let user = principal.kind() == PrincipalKind::User;
        assert_eq!(
            user, asked,
            "a user without the resolver, or a machine after it"
        );
        assert_eq!(
            principal.attribute::<String>("forwarded_by"),
            proxy.map(|proxy| proxy.to_string())
        );
    }
    let Some(leaf) = leaf else {
        if asked {
            // Arbitrary or mutated bytes reached the resolver only if they verify
            // against the users' CA, which needs its signature: a changed byte never
            // does.
            panic!("bytes that are not a certificate the users' CA issued reached the resolver");
        }
        return;
    };

    let now = now();
    let (not_before, not_after) = leaf.validity();
    if now < not_before || now > not_after {
        assert!(
            matches!(result, Err(CertificateError::Expired)),
            "{result:?}"
        );
        assert!(!asked);
        return;
    }
    if leaf.by_users_ca && leaf.for_clients() {
        assert!(asked, "the users' CA's certificate was not resolved");
        let named = leaf.common_name.as_deref().filter(|cn| cn.starts_with('p'));
        match (named, &result) {
            (Some(cn), Ok(principal)) => {
                assert_eq!(principal.kind(), PrincipalKind::User);
                assert_eq!(principal.id(), format!("person-{cn}"));
            }
            (None, Err(CertificateError::NoUser)) => {}
            (named, other) => panic!("the user {named:?} resolved to {other:?}"),
        }
    } else {
        assert!(!asked, "a machine's certificate was resolved as a user's");
        let escaped = field == PrincipalIdField::Subject
            && leaf.common_name.as_deref().is_some_and(|cn| !simple(cn));
        match (expected_id(leaf, field), &result) {
            // RFC 4514 escapes such a name; the subject is still the one field named.
            (Some(_), Ok(principal)) if escaped => {
                assert_eq!(principal.kind(), PrincipalKind::Certificate);
                assert!(principal.id().starts_with("CN="), "{}", principal.id());
            }
            (Some(id), Ok(principal)) => {
                assert_eq!(principal.kind(), PrincipalKind::Certificate);
                assert_eq!(principal.id(), id);
            }
            (None, Err(CertificateError::NoPrincipalId(named))) => assert_eq!(*named, field),
            (id, result) => panic!("expected {id:?}, got {result:?}"),
        }
    }
    let Ok(principal) = result else { return };
    let list = |name: &str| principal.attribute::<Vec<String>>(name).unwrap_or_default();
    assert_eq!(list("san_uri"), leaf.uris);
    assert_eq!(list("san_dns"), leaf.dns);
    assert_eq!(list("san_email"), leaf.emails);
    assert_eq!(principal.attribute::<u64>("not_before"), Some(not_before));
    assert_eq!(principal.attribute::<u64>("not_after"), Some(not_after));
    assert_eq!(
        principal.attribute::<String>("serial"),
        Some(serial_text(&leaf.serial))
    );
    if let Some(cn) = leaf.common_name.as_deref().filter(|cn| simple(cn)) {
        assert_eq!(
            principal.attribute::<String>("subject"),
            Some(format!("CN={cn}"))
        );
    }
}

/// A common name RFC 4514 writes as it is.
fn simple(cn: &str) -> bool {
    !cn.is_empty() && cn.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The id `field` names in `leaf`, by [`PrincipalIdField`]'s documentation: a value
/// that is blank counts as none.
fn expected_id(leaf: &Leaf, field: PrincipalIdField) -> Option<String> {
    let first = |values: &[String]| values.first().cloned();
    let present = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
    match field {
        PrincipalIdField::UriSanOrCommonName => {
            present(first(&leaf.uris)).or_else(|| present(leaf.common_name.clone()))
        }
        PrincipalIdField::UriSan => present(first(&leaf.uris)),
        PrincipalIdField::DnsSan => present(first(&leaf.dns)),
        PrincipalIdField::EmailSan => present(first(&leaf.emails)),
        PrincipalIdField::CommonName => present(leaf.common_name.clone()),
        PrincipalIdField::Subject => leaf.common_name.as_ref().map(|cn| format!("CN={cn}")),
    }
}

/// A serial as the documentation writes it: hex bytes in uppercase, joined by colons.
/// The strategy's serials are minimal positive integers already (no leading zero byte,
/// the high bit clear), so DER writes their bytes as they are.
fn serial_text(serial: &[u8]) -> String {
    serial
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn field() -> impl Strategy<Value = PrincipalIdField> {
        prop::sample::select(vec![
            PrincipalIdField::UriSanOrCommonName,
            PrincipalIdField::UriSan,
            PrincipalIdField::DnsSan,
            PrincipalIdField::EmailSan,
            PrincipalIdField::CommonName,
            PrincipalIdField::Subject,
        ])
    }

    fn leaf() -> impl Strategy<Value = Leaf> {
        let cn = prop::option::of(prop_oneof![
            4 => "[a-z][a-z0-9-]{0,8}",
            1 => prop::sample::select(vec![" ", "", "admin", "System[x]", "a,b=c", "ü"]).prop_map(str::to_string),
        ]);
        let uris = prop::collection::vec(
            prop_oneof![
                3 => "spiffe://cluster\\.local/ns/[a-z]{1,4}/sa/[a-z]{1,6}",
                1 => Just(" ".to_string()),
            ],
            0..3,
        );
        let dns = prop::collection::vec("[a-z]{1,6}\\.example", 0..3);
        let emails = prop::collection::vec("[a-z]{1,5}@[a-z]{1,5}\\.example", 0..3);
        let validity = prop_oneof![
            8 => Just((-1, 1)),
            1 => Just((-3, -1)),
            1 => Just((1, 3)),
        ];
        (
            cn,
            uris,
            dns,
            emails,
            (1u8..0x80, prop::collection::vec(any::<u8>(), 0..19))
                .prop_map(|(first, rest)| [vec![first], rest].concat()),
            validity,
            any::<bool>(),
            extensions(),
        )
            .prop_map(
                |(
                    common_name,
                    uris,
                    dns,
                    emails,
                    serial,
                    (nb, na),
                    by_users_ca,
                    (usages, basic),
                )| Leaf {
                    common_name,
                    uris,
                    dns,
                    emails,
                    serial,
                    not_before_years: nb,
                    not_after_years: na,
                    by_users_ca,
                    usages,
                    basic,
                },
            )
    }

    /// Mostly a client certificate's extensions, else others a leaf may carry.
    fn extensions() -> impl Strategy<Value = (Vec<ExtendedKeyUsagePurpose>, Basic)> {
        use ExtendedKeyUsagePurpose::*;
        let usages = prop_oneof![
            6 => Just(vec![ClientAuth]),
            1 => Just(vec![]),
            1 => Just(vec![ServerAuth]),
            1 => Just(vec![ServerAuth, ClientAuth]),
            1 => Just(vec![CodeSigning, EmailProtection]),
            1 => Just(vec![Any]),
        ];
        let basic = prop_oneof![
            6 => Just(Basic::Absent),
            1 => Just(Basic::NotCa),
            1 => Just(Basic::Ca),
        ];
        (usages, basic)
    }

    fn proxy() -> impl Strategy<Value = Option<IpAddr>> {
        prop::option::of(
            prop::sample::select(vec!["10.0.0.7", "2001:db8::1"]).prop_map(|p| p.parse().unwrap()),
        )
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(128))]

        #[test]
        fn a_certificate_names_its_principal_by_its_issuer_and_field(
            leaf in leaf(),
            field in field(),
            proxy in proxy(),
        ) {
            if let Some(der) = issue(&leaf) {
                certificate(&der, Some(&leaf), field, proxy);
            }
        }

        #[test]
        fn a_changed_certificate_is_never_a_users(
            leaf in leaf(),
            at in any::<prop::sample::Index>(),
            byte in any::<u8>(),
            field in field(),
        ) {
            let Some(mut der) = issue(&leaf) else { return Ok(()) };
            let at = at.index(der.len());
            prop_assume!(der[at] != byte);
            der[at] = byte;
            certificate(&der, None, field, None);
        }

        #[test]
        fn any_bytes_are_refused_or_a_machine(
            bytes in prop::collection::vec(any::<u8>(), 0..300),
            field in field(),
        ) {
            certificate(&bytes, None, field, None);
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        let leaf = |cn: Option<&str>, uris: &[&str], by_users_ca: bool| Leaf {
            common_name: cn.map(str::to_string),
            uris: uris.iter().map(|u| u.to_string()).collect(),
            dns: vec![],
            emails: vec!["ops@shop.example".into()],
            serial: vec![0x01, 0xa4],
            not_before_years: -1,
            not_after_years: 1,
            by_users_ca,
            usages: vec![ExtendedKeyUsagePurpose::ClientAuth],
            basic: Basic::Absent,
        };
        for leaf in [
            leaf(
                Some("orders"),
                &["spiffe://cluster.local/ns/shop/sa/orders"],
                false,
            ),
            leaf(Some("orders"), &[], false),
            leaf(None, &[], false),
            leaf(Some("pat"), &[], true),
            leaf(Some("quinn"), &[], true),
            Leaf {
                usages: vec![ExtendedKeyUsagePurpose::ServerAuth],
                ..leaf(Some("pat"), &[], true)
            },
            Leaf {
                basic: Basic::Ca,
                ..leaf(
                    Some("pat"),
                    &["spiffe://cluster.local/ns/shop/sa/pat"],
                    true,
                )
            },
            Leaf {
                usages: vec![],
                ..leaf(Some("pat"), &[], true)
            },
        ] {
            let der = issue(&leaf).unwrap();
            for field in [
                PrincipalIdField::UriSanOrCommonName,
                PrincipalIdField::EmailSan,
                PrincipalIdField::DnsSan,
                PrincipalIdField::Subject,
            ] {
                certificate(&der, Some(&leaf), field, None);
            }
        }
        assert_eq!(serial_text(&[0x01, 0xa4]), "01:A4");
    }
}
