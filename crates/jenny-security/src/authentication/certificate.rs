//! Client certificates as credentials (ADR-023).
//!
//! A [`Credentials::Certificate`](jenny_core::domain::Credentials::Certificate) is a
//! chain that was verified before it got here: by the server's TLS handshake, against
//! its `client_ca` (and its CRLs), or by a trusted proxy that forwarded it in a header
//! ([`ClientCertificate::forwarded`], against the proxy's own CA; `server.tls`' CRLs do
//! not apply to it). So nothing here verifies a signature again. The validity period is
//! checked on every request, though: a connection outlives its handshake, and a leaf
//! past its `notAfter` (or before its `notBefore`) is refused as expired, while one
//! revoked after its connection opened is not seen (CRLs apply at the handshake). This
//! module reads what the leaf says and turns it into a [`Principal`]:
//!
//! | attribute | value |
//! |---|---|
//! | `subject` | the subject's distinguished name, RFC 4514 (`CN=orders,O=Shop`) |
//! | `san_dns` | the DNS names among the subject alternative names, a list |
//! | `san_email` | the email addresses (`rfc822Name`) among them, a list |
//! | `san_uri` | the URIs among them, a list: SPIFFE ids are here |
//! | `issuer` | the issuer's distinguished name, RFC 4514 |
//! | `serial` | the serial number, hex bytes joined by colons (`01:A4:…`) |
//! | `not_before`, `not_after` | the validity period, in seconds since the Unix epoch |
//! | `forwarded_by` | only on a certificate a trusted proxy forwarded in a header: the proxy's IP address |
//!
//! A [forwarded](ClientCertificate::forwarded) certificate is authenticated exactly like
//! one from the server's own handshake. Its chain was verified by the proxy, not here:
//! the proxies the server trusts (`server.forwarded_client_cert.trusted_proxies`) are the
//! security boundary. Code tells the two apart by [`ClientCertificate::forwarded_by`].
//! The `forwarded_by` attribute is informational: a JWT's extra claims become
//! attributes too, so a token can carry one of that name.
//!
//! The principal's id is the field [`PrincipalIdField`] names: by default the first URI
//! SAN, so a SPIFFE id (`spiffe://cluster.local/ns/shop/sa/orders`), else the subject's
//! common name. A certificate without that field is refused. The credential is a
//! [`Certificate`](CredentialKind::Certificate) one whose id is the issuer and the
//! serial (`<issuer>/<serial>`), which together name one certificate.
//!
//! Cedar tells a certificate's principal apart from a token's by its entity type, not
//! its id: [`CedarAuthorizer`](crate::CedarAuthorizer) makes it
//! `Certificate::"<id>"`, never `User::"<id>"` (see
//! [Client certificates](crate::authorization#client-certificates-certificate)). So a
//! certificate with `CN=admin` matches no policy written for the user `admin`, whose
//! token says `sub: admin`, and the other way round:
//!
//! ```cedar
//! permit (principal == User::"admin", action, resource);           // a token's `admin` only
//! permit (principal == Certificate::"admin", action, resource);    // a certificate's only
//! permit (principal is Certificate, action == Action::"GET", resource)
//! when { principal.san_uri.contains("spiffe://cluster.local/ns/shop/sa/orders") };
//! ```
//!
//! With a Cedar schema, declare `Certificate` (`docs/data/cedar/http.cedarschema` does),
//! or every request a certificate makes is denied. A certificate caller cannot
//! [mint](crate::authentication::signed_key::SignedKeys::mint_for) a signed key, which
//! would be a `User` of the same id. Outside Cedar it is not `admin` either (ADR-023
//! Decisions 5): the events it raises carry `caller-subject: Certificate[admin]`, it is
//! the scope member `certificate.admin`, and it has no stored profile. Tell the two
//! apart in code with `Principal::is_certificate`.
//!
//! ```
//! use jenny_security::authentication::certificate::{CertificateAuthConfig, PrincipalIdField};
//! use jenny_security::AuthenticationConfig;
//!
//! let authentication = AuthenticationConfig::default().with_certificates_enabled(
//!     CertificateAuthConfig::default().with_principal_id(PrincipalIdField::CommonName),
//! );
//! # let _ = authentication;
//! ```
//!
//! The attribute names are ADR-024's to refine.

use jenny_core::domain::{ClientCertificate, CredentialDescriptor, CredentialKind, Principal};
use serde::Deserialize;
use x509_cert::Certificate;
use x509_cert::der::Decode;
use x509_cert::ext::pkix::SubjectAltName;
use x509_cert::ext::pkix::name::GeneralName;

/// Which field of a certificate becomes the principal's id.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalIdField {
    /// The first URI SAN (a SPIFFE id), else the subject's common name.
    #[default]
    UriSanOrCommonName,
    /// The first URI SAN.
    UriSan,
    /// The first DNS SAN.
    DnsSan,
    /// The first email SAN.
    EmailSan,
    /// The subject's common name.
    CommonName,
    /// The whole subject, RFC 4514.
    Subject,
}

impl PrincipalIdField {
    fn as_str(self) -> &'static str {
        match self {
            Self::UriSanOrCommonName => "uri_san_or_common_name",
            Self::UriSan => "uri_san",
            Self::DnsSan => "dns_san",
            Self::EmailSan => "email_san",
            Self::CommonName => "common_name",
            Self::Subject => "subject",
        }
    }
}

/// How client certificates authenticate: which field names the principal.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CertificateAuthConfig {
    pub principal_id: PrincipalIdField,
}

impl CertificateAuthConfig {
    pub fn with_principal_id(mut self, field: PrincipalIdField) -> Self {
        self.principal_id = field;
        self
    }

    /// The principal a verified certificate stands for.
    pub fn principal(
        &self,
        certificate: &ClientCertificate,
    ) -> Result<Principal, CertificateError> {
        let fields = CertificateFields::parse(certificate.leaf())?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        if now > fields.not_after || now < fields.not_before {
            return Err(CertificateError::Expired);
        }
        let id = fields
            .principal_id(self.principal_id)
            .ok_or(CertificateError::NoPrincipalId(self.principal_id))?
            .to_string();
        let credential = CredentialDescriptor::new(CredentialKind::Certificate)
            .with_id(format!("{}/{}", fields.issuer, fields.serial))
            .with_expires_at_unix(fields.not_after);
        let mut principal = Principal::builder(id);
        if let Some(proxy) = certificate.forwarded_by() {
            principal = principal.with_attribute("forwarded_by", proxy.to_string());
        }
        Ok(principal
            .with_attribute("subject", fields.subject)
            .with_attribute("san_dns", fields.san_dns)
            .with_attribute("san_email", fields.san_email)
            .with_attribute("san_uri", fields.san_uri)
            .with_attribute("issuer", fields.issuer)
            .with_attribute("serial", fields.serial)
            .with_attribute("not_before", fields.not_before)
            .with_attribute("not_after", fields.not_after)
            .build_certificate()
            .with_credential(credential))
    }
}

/// Why a certificate was refused.
#[derive(Debug, thiserror::Error)]
pub enum CertificateError {
    /// The leaf is not an X.509 certificate this module can read.
    #[error("the client certificate does not parse: {0}")]
    Malformed(String),
    /// The leaf has no value for the field that names the principal.
    #[error("the client certificate has no {} to name its principal", .0.as_str())]
    NoPrincipalId(PrincipalIdField),
    /// The leaf is outside its validity period: its connection outlived it.
    #[error("the client certificate is outside its validity period")]
    Expired,
}

/// What a certificate says, as the attributes carry it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateFields {
    pub subject: String,
    pub common_name: Option<String>,
    pub san_dns: Vec<String>,
    pub san_email: Vec<String>,
    pub san_uri: Vec<String>,
    pub issuer: String,
    pub serial: String,
    pub not_before: u64,
    pub not_after: u64,
}

impl CertificateFields {
    /// Read a DER certificate.
    pub fn parse(der: &[u8]) -> Result<Self, CertificateError> {
        let malformed = |e: x509_cert::der::Error| CertificateError::Malformed(e.to_string());
        let certificate = Certificate::from_der(der).map_err(malformed)?;
        let tbs = certificate.tbs_certificate();
        let common_name = tbs
            .subject()
            .common_name()
            .map_err(malformed)?
            .map(String::from);
        let (mut san_dns, mut san_email, mut san_uri) = (Vec::new(), Vec::new(), Vec::new());
        if let Some((_, SubjectAltName(names))) =
            tbs.get_extension::<SubjectAltName>().map_err(malformed)?
        {
            for name in names {
                match name {
                    GeneralName::DnsName(dns) => san_dns.push(dns.to_string()),
                    GeneralName::Rfc822Name(email) => san_email.push(email.to_string()),
                    GeneralName::UniformResourceIdentifier(uri) => san_uri.push(uri.to_string()),
                    _ => {}
                }
            }
        }
        let validity = tbs.validity();
        Ok(Self {
            subject: tbs.subject().to_string(),
            common_name,
            san_dns,
            san_email,
            san_uri,
            issuer: tbs.issuer().to_string(),
            serial: tbs.serial_number().to_string(),
            not_before: validity.not_before.to_unix_duration().as_secs(),
            not_after: validity.not_after.to_unix_duration().as_secs(),
        })
    }

    /// The value `field` names, if the certificate has one.
    pub fn principal_id(&self, field: PrincipalIdField) -> Option<&str> {
        fn first(values: &[String]) -> Option<&str> {
            values.first().map(String::as_str)
        }
        let value = match field {
            PrincipalIdField::UriSanOrCommonName => first(&self.san_uri)
                .filter(|v| !v.trim().is_empty())
                .or(self.common_name.as_deref()),
            PrincipalIdField::UriSan => first(&self.san_uri),
            PrincipalIdField::DnsSan => first(&self.san_dns),
            PrincipalIdField::EmailSan => first(&self.san_email),
            PrincipalIdField::CommonName => self.common_name.as_deref(),
            PrincipalIdField::Subject => Some(self.subject.as_str()),
        };
        value.filter(|v| !v.trim().is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};

    fn issue(cn: Option<&str>, sans: Vec<SanType>) -> ClientCertificate {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        if let Some(cn) = cn {
            params.distinguished_name.push(DnType::CommonName, cn);
        }
        params.subject_alt_names = sans;
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&[0x01, 0xa4]));
        sign(params)
    }

    fn sign(params: CertificateParams) -> ClientCertificate {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::default();
        ca.distinguished_name = DistinguishedName::new();
        ca.distinguished_name.push(DnType::CommonName, "Test CA");
        ca.distinguished_name.push(DnType::OrganizationName, "Shop");
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let issuer = rcgen::Issuer::new(ca, ca_key);

        let key = KeyPair::generate().unwrap();
        let leaf = params.signed_by(&key, &issuer).unwrap();
        ClientCertificate::new(leaf.der().to_vec(), [])
    }

    fn uri(value: &str) -> SanType {
        SanType::URI(value.try_into().unwrap())
    }

    #[test]
    fn a_spiffe_id_names_the_principal_and_every_field_is_an_attribute() {
        let certificate = issue(
            Some("orders"),
            vec![
                uri("spiffe://cluster.local/ns/shop/sa/orders"),
                SanType::DnsName("orders.shop.svc".try_into().unwrap()),
                SanType::Rfc822Name("ops@shop.example".try_into().unwrap()),
            ],
        );
        let principal = CertificateAuthConfig::default()
            .principal(&certificate)
            .unwrap();
        assert_eq!(principal.id(), "spiffe://cluster.local/ns/shop/sa/orders");
        let text = |name: &str| principal.attribute::<String>(name).unwrap();
        let list = |name: &str| principal.attribute::<Vec<String>>(name).unwrap();
        assert_eq!(text("subject"), "CN=orders");
        // RFC 4514 lists the most significant RDN last; rcgen writes them in order.
        let issuer = text("issuer");
        assert!(
            issuer.contains("CN=Test CA") && issuer.contains("O=Shop"),
            "{issuer}"
        );
        assert_eq!(text("serial"), "01:A4");
        assert_eq!(
            list("san_uri"),
            ["spiffe://cluster.local/ns/shop/sa/orders"]
        );
        assert_eq!(list("san_dns"), ["orders.shop.svc"]);
        assert_eq!(list("san_email"), ["ops@shop.example"]);
        let not_before = principal.attribute::<u64>("not_before").unwrap();
        let not_after = principal.attribute::<u64>("not_after").unwrap();
        assert!(not_before < not_after);

        let credential = principal.credential().unwrap();
        assert_eq!(credential.kind(), CredentialKind::Certificate);
        assert_eq!(credential.id(), Some(format!("{issuer}/01:A4").as_str()));
        let cx = jenny_core::port::Context::new().with_principal(principal.clone());
        assert_eq!(
            cx.credential_expiry().map(|at| at.timestamp()),
            Some(not_after as i64),
            "its notAfter"
        );
        assert!(!credential.is_restricted());
        assert_eq!(principal.attribute::<String>("forwarded_by"), None);
    }

    #[test]
    fn a_forwarded_certificate_authenticates_the_same_and_names_its_proxy() {
        let direct = issue(Some("orders"), vec![]);
        let proxy: std::net::IpAddr = "10.0.0.7".parse().unwrap();
        let forwarded = ClientCertificate::forwarded(direct.leaf().to_vec(), [], proxy);
        let config = CertificateAuthConfig::default();
        let (direct, forwarded) = (
            config.principal(&direct).unwrap(),
            config.principal(&forwarded).unwrap(),
        );
        assert_eq!(forwarded.id(), direct.id());
        assert_eq!(forwarded.credential(), direct.credential());
        assert_eq!(
            forwarded.attribute::<String>("forwarded_by").as_deref(),
            Some("10.0.0.7")
        );
        let mut without = forwarded.attributes().clone();
        without.remove("forwarded_by");
        assert_eq!(&without, direct.attributes());
    }

    #[test]
    fn without_a_uri_san_the_common_name_names_the_principal() {
        let certificate = issue(
            Some("billing"),
            vec![SanType::DnsName("billing.shop.svc".try_into().unwrap())],
        );
        let principal = CertificateAuthConfig::default()
            .principal(&certificate)
            .unwrap();
        assert_eq!(principal.id(), "billing");
        assert!(
            principal
                .attribute::<Vec<String>>("san_uri")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn the_field_is_configurable_and_a_missing_one_is_refused() {
        let certificate = issue(
            Some("billing"),
            vec![SanType::DnsName("billing.shop.svc".try_into().unwrap())],
        );
        let by = |field| {
            CertificateAuthConfig::default()
                .with_principal_id(field)
                .principal(&certificate)
        };
        assert_eq!(
            by(PrincipalIdField::DnsSan).unwrap().id(),
            "billing.shop.svc"
        );
        assert_eq!(by(PrincipalIdField::CommonName).unwrap().id(), "billing");
        assert_eq!(by(PrincipalIdField::Subject).unwrap().id(), "CN=billing");
        let err = by(PrincipalIdField::UriSan).unwrap_err();
        assert!(matches!(err, CertificateError::NoPrincipalId(_)));
        assert!(err.to_string().contains("uri_san"), "{err}");

        let anonymous = issue(None, vec![]);
        assert!(
            CertificateAuthConfig::default()
                .principal(&anonymous)
                .is_err()
        );
    }

    #[test]
    fn a_leaf_outside_its_validity_period_is_refused_as_expired() {
        let mut params = CertificateParams::new(vec!["old.shop.svc".to_string()]).unwrap();
        params.distinguished_name.push(DnType::CommonName, "old");
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        let err = CertificateAuthConfig::default()
            .principal(&sign(params))
            .unwrap_err();
        assert!(matches!(err, CertificateError::Expired), "{err}");

        let mut params = CertificateParams::new(vec!["new.shop.svc".to_string()]).unwrap();
        params.not_before = rcgen::date_time_ymd(3000, 1, 1);
        params.not_after = rcgen::date_time_ymd(3001, 1, 1);
        let err = CertificateAuthConfig::default()
            .principal(&sign(params))
            .unwrap_err();
        assert!(matches!(err, CertificateError::Expired), "{err}");
    }

    #[test]
    fn a_leaf_that_is_not_a_certificate_is_malformed() {
        let err = CertificateAuthConfig::default()
            .principal(&ClientCertificate::new(b"not der".to_vec(), []))
            .unwrap_err();
        assert!(matches!(err, CertificateError::Malformed(_)), "{err}");
    }

    #[test]
    fn the_field_reads_from_configuration() {
        let config: CertificateAuthConfig =
            serde_json::from_str(r#"{"principal_id": "dns_san"}"#).unwrap();
        assert_eq!(config.principal_id, PrincipalIdField::DnsSan);
        assert_eq!(
            serde_json::from_str::<CertificateAuthConfig>("{}").unwrap(),
            CertificateAuthConfig::default()
        );
    }
}
