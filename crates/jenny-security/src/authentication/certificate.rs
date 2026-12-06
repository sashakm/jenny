//! Client certificates as credentials (ADR-023).
//!
//! A [`Credentials::Certificate`](jenny_core::domain::Credentials::Certificate) is a
//! chain that was verified before it got here: by the server's TLS handshake, against
//! its `client_ca` (and its CRLs), or by a trusted proxy that forwarded it in a header
//! ([`ClientCertificate::forwarded`], against the proxy's own CA; `server.tls`' CRLs do
//! not apply to it). So nothing here verifies a signature again to accept it (only to
//! tell [users' certificates](#users-certificates) apart). The validity period is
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
//! ### Machine certificates
//!
//! A certificate no [listed user issuer](#users-certificates) issued is a machine's: a
//! [`PrincipalKind::Certificate`](jenny_core::domain::PrincipalKind::Certificate)
//! principal. Its id is the field [`PrincipalIdField`] names: by default the first URI
//! SAN, so a SPIFFE id (`spiffe://cluster.local/ns/shop/sa/orders`), else the subject's
//! common name. A certificate without that field is refused. The credential is a
//! [`Certificate`](CredentialKind::Certificate) one whose id is the issuer and the
//! serial (`<issuer>/<serial>`), which together name one certificate.
//!
//! Cedar tells a machine certificate apart from a token's principal by its entity type, not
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
//! or every request a certificate makes is denied. A machine certificate cannot
//! [mint](crate::authentication::signed_key::SignedKeys::mint_for) a signed key, which
//! would be a `User` of the same id. Outside Cedar it is not `admin` either (ADR-023
//! Decisions 5): the events it raises carry `caller-subject: Certificate[admin]`, it is
//! the scope member `certificate.admin`, and it has no stored profile. Tell the two
//! apart in code with `Principal::is_certificate`.
//!
//! ### Users' certificates
//!
//! An organisation's internal CA may issue certificates *to people*, as one more
//! credential of a user the service knows (ADR-023 Decisions 6). List those CAs
//! ([`CertificateAuthConfig::with_user_issuer`], or `security.certificates.user_issuers`
//! in `jenny-server`) and attach a [`CertificateUsers`] resolver
//! ([`CertificateAuthConfig::with_users`]). A certificate whose leaf verifies against a
//! listed CA as a trust anchor, with the intermediates it came with (`rustls-webpki`,
//! client-auth usage, now), is a user's:
//!
//! - the resolver names the user, and the principal is that
//!   [`User`](jenny_core::domain::PrincipalKind::User): `User::"<id>"` in Cedar, the
//!   member `user.<id>`, their profile and `profile` sources, `caller-subject:
//!   User[<id>]`, and it may mint keys. It keeps the certificate's attributes, and its
//!   credential is the same `Certificate` one, `<issuer>/<serial>`;
//! - the resolver's `None` refuses it (401, reason `other`, logged at `warn` without
//!   personal data): it never falls back to a machine certificate;
//! - the resolver's error refuses it as unavailable (503): `retry_after` from
//!   [`DomainError::Unavailable`], else [`RESOLVER_RETRY_AFTER`];
//! - without a resolver, it is refused (401) as a configuration mistake.
//!
//! The leaf is verified, not matched by issuer name: any other CA the TLS `client_ca`
//! trusts could issue a sub-CA of the same name. A leaf that does not verify (a root
//! listed and the intermediate not sent, an extended key usage without `clientAuth`)
//! is a machine certificate, named by [`principal_id`](CertificateAuthConfig::principal_id)
//! like any other. A proxy may forward the leaf without intermediates, so list the CA
//! that issues the leaves (any CA certificate can be an anchor), or make sure clients
//! send theirs. CRLs and OCSP are not checked here beyond what the handshake applied.
//!
//! ```
//! use std::sync::Arc;
//! use jenny_security::authentication::certificate::{
//!     CertificateAuthConfig, CertificateFields, CertificateUser, CertificateUsers,
//! };
//! use jenny_security::{AuthenticationConfig, ClientCertificate};
//! use jenny_core::domain::DomainError;
//!
//! struct ByEmail;
//! #[async_trait::async_trait]
//! impl CertificateUsers for ByEmail {
//!     async fn user(
//!         &self,
//!         fields: &CertificateFields,
//!         _: &ClientCertificate,
//!     ) -> Result<Option<CertificateUser>, DomainError> {
//!         Ok(fields.san_email.first().map(|email| CertificateUser::new(email.as_str())))
//!     }
//! }
//!
//! # fn people_ca() -> Vec<u8> {
//! #     let key = rcgen::KeyPair::generate().unwrap();
//! #     let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
//! #     ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
//! #     ca.self_signed(&key).unwrap().der().to_vec()
//! # }
//! let certificates = CertificateAuthConfig::default()
//!     .with_user_issuer(people_ca())?
//!     .with_users(Arc::new(ByEmail));
//! let authentication = AuthenticationConfig::default().with_certificates_enabled(certificates);
//! # let _ = authentication;
//! # Ok::<(), jenny_security::authentication::certificate::CertificateError>(())
//! ```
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

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jenny_core::domain::{
    ClientCertificate, CredentialDescriptor, CredentialKind, DomainError, Principal,
};
use rustls_pki_types::{CertificateDer, TrustAnchor, UnixTime};
use serde::Deserialize;
use tracing::warn;
use x509_cert::Certificate;
use x509_cert::der::Decode;
use x509_cert::ext::pkix::SubjectAltName;
use x509_cert::ext::pkix::name::GeneralName;

/// How long a caller is told to wait when a [`CertificateUsers`] resolver failed with
/// anything but [`DomainError::Unavailable`]: its backing store is the problem, not the
/// credential.
pub const RESOLVER_RETRY_AFTER: Duration = Duration::from_secs(5);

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

/// The user a certificate a listed CA issued is a credential of (ADR-023 Decisions 6):
/// what a [`CertificateUsers`] resolver answers. Only an id for now; the user's
/// attributes come from the identity schema and their profile, as for any user.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CertificateUser {
    id: String,
}

impl CertificateUser {
    /// The user `id`, as the service's tokens name them (a token's `sub`).
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Resolves a certificate a [listed user issuer](CertificateAuthConfig::with_user_issuer)
/// issued to the user it is a credential of (ADR-023 Decisions 6). The service
/// implements it and attaches it with [`CertificateAuthConfig::with_users`] in `main`.
///
/// jenny assumes nothing about how a certificate's fields map to users: a resolver may
/// compare an email SAN with a directory, look up a serial, or parse an extension from
/// the raw DER ([`ClientCertificate::leaf`]). The certificate has already verified
/// against a listed CA and is inside its validity period.
///
/// ```
/// use jenny_security::authentication::certificate::{
///     CertificateFields, CertificateUser, CertificateUsers,
/// };
/// use jenny_security::ClientCertificate;
/// use jenny_core::domain::DomainError;
///
/// /// People's certificates carry their email; the directory knows their ids.
/// struct Directory(std::collections::HashMap<String, String>);
///
/// #[async_trait::async_trait]
/// impl CertificateUsers for Directory {
///     async fn user(
///         &self,
///         fields: &CertificateFields,
///         _: &ClientCertificate,
///     ) -> Result<Option<CertificateUser>, DomainError> {
///         Ok(fields
///             .san_email
///             .first()
///             .and_then(|email| self.0.get(email))
///             .map(CertificateUser::new))
///     }
/// }
/// ```
#[async_trait]
pub trait CertificateUsers: Send + Sync + 'static {
    /// The user `certificate` is a credential of, or `None` when it is no one's.
    ///
    /// `None` refuses the certificate (401); it never falls back to a machine
    /// certificate. An error refuses it as unavailable (503): with
    /// [`DomainError::Unavailable`]'s `retry_after`, else [`RESOLVER_RETRY_AFTER`].
    /// The error is logged at `warn` as it is, so keep personal data out of it.
    async fn user(
        &self,
        fields: &CertificateFields,
        certificate: &ClientCertificate,
    ) -> Result<Option<CertificateUser>, DomainError>;
}

/// How client certificates authenticate: which field names a machine certificate, and
/// which CAs issue users' certificates (ADR-023 Decisions 6).
///
/// A certificate whose leaf verifies, with the intermediates it came with, against one
/// of the [user issuers](Self::with_user_issuer) as trust anchors is a user's: the
/// [resolver](Self::with_users) names the user, and the principal is that
/// [`User`](jenny_core::domain::PrincipalKind::User). Every other certificate is a
/// machine certificate named by [`principal_id`](Self::principal_id).
///
/// Deserialised, it reads `principal_id` only: `jenny-server`'s `security.certificates`
/// reads the user issuers' files (`JennyServer::certificates`).
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CertificateAuthConfig {
    pub principal_id: PrincipalIdField,
    #[serde(skip)]
    user_issuers: Vec<TrustAnchor<'static>>,
    #[serde(skip)]
    users: Option<Arc<dyn CertificateUsers>>,
}

impl std::fmt::Debug for CertificateAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertificateAuthConfig")
            .field("principal_id", &self.principal_id)
            .field("user_issuers", &self.user_issuers.len())
            .field("users", &self.users.as_ref().map(|_| "CertificateUsers"))
            .finish()
    }
}

/// How a certificate that verified against a listed user issuer was resolved.
enum Resolution {
    User(CertificateUser),
    Refused(CertificateError),
}

impl CertificateAuthConfig {
    pub fn with_principal_id(mut self, field: PrincipalIdField) -> Self {
        self.principal_id = field;
        self
    }

    /// List a CA, as one DER certificate, whose certificates are users'. Any CA
    /// certificate can be the anchor: list the one that issues the leaves when a proxy
    /// forwards them without intermediates. Refused when it is not a certificate that
    /// can be a trust anchor.
    pub fn with_user_issuer(mut self, der: impl Into<Vec<u8>>) -> Result<Self, CertificateError> {
        let der = CertificateDer::from(der.into());
        let anchor = webpki::anchor_from_trusted_cert(&der)
            .map_err(|e| CertificateError::Issuer(e.to_string()))?
            .to_owned();
        self.user_issuers.push(anchor);
        Ok(self)
    }

    /// How many CAs issue users' certificates.
    pub fn user_issuers(&self) -> usize {
        self.user_issuers.len()
    }

    /// Resolve users' certificates with `users`. Without it, a certificate a listed CA
    /// issued is refused (401): listing a CA says its certificates are people's.
    pub fn with_users(mut self, users: Arc<dyn CertificateUsers>) -> Self {
        self.users = Some(users);
        self
    }

    /// The principal a verified certificate stands for: the user the
    /// [resolver](Self::with_users) names when a listed CA issued it, else the machine
    /// certificate [`principal_id`](Self::principal_id) names.
    pub async fn principal(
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
        let credential = CredentialDescriptor::new(CredentialKind::Certificate)
            .with_id(format!("{}/{}", fields.issuer, fields.serial))
            .with_expires_at_unix(fields.not_after);
        if self.issued_to_a_user(certificate, now) {
            return match self.resolve(&fields, certificate).await {
                Resolution::User(user) => Ok(attributes(user.id, &fields, certificate)
                    .build()
                    .with_credential(credential)),
                Resolution::Refused(e) => Err(e),
            };
        }
        let id = fields
            .principal_id(self.principal_id)
            .ok_or(CertificateError::NoPrincipalId(self.principal_id))?
            .to_string();
        Ok(attributes(id, &fields, certificate)
            .build_certificate()
            .with_credential(credential))
    }

    /// Whether the leaf verifies against a listed user issuer, with the intermediates
    /// it came with, for client authentication at `now`.
    fn issued_to_a_user(&self, certificate: &ClientCertificate, now: u64) -> bool {
        if self.user_issuers.is_empty() {
            return false;
        }
        let leaf = CertificateDer::from(certificate.leaf());
        let Ok(leaf) = webpki::EndEntityCert::try_from(&leaf) else {
            return false;
        };
        let intermediates: Vec<CertificateDer<'_>> = certificate
            .intermediates()
            .iter()
            .map(|der| CertificateDer::from(der.as_slice()))
            .collect();
        leaf.verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            &self.user_issuers,
            &intermediates,
            UnixTime::since_unix_epoch(Duration::from_secs(now)),
            webpki::KeyUsage::client_auth(),
            None,
            None,
        )
        .is_ok()
    }

    async fn resolve(
        &self,
        fields: &CertificateFields,
        certificate: &ClientCertificate,
    ) -> Resolution {
        let Some(users) = &self.users else {
            // A configuration mistake: said once, not on every request.
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                warn!(
                    "certificates from listed user issuers are refused: no CertificateUsers \
                     resolver is configured (CertificateAuthConfig::with_users)"
                )
            });
            return Resolution::Refused(CertificateError::NoResolver);
        };
        match users.user(fields, certificate).await {
            Ok(Some(user)) => Resolution::User(user),
            Ok(None) => {
                // No personal data: the certificate's fields are the user's.
                warn!("a certificate from a listed user issuer matches no user; refused");
                Resolution::Refused(CertificateError::NoUser)
            }
            Err(e) => {
                let retry_after = match &e {
                    DomainError::Unavailable { retry_after, .. } => *retry_after,
                    _ => RESOLVER_RETRY_AFTER,
                };
                warn!(error = %e.report(), "the certificate users resolver failed");
                Resolution::Refused(CertificateError::Unavailable { retry_after })
            }
        }
    }
}

/// `id` with the certificate's fields as attributes, for a user or a machine.
fn attributes(
    id: String,
    fields: &CertificateFields,
    certificate: &ClientCertificate,
) -> jenny_core::domain::PrincipalBuilder {
    let mut principal = Principal::builder(id);
    if let Some(proxy) = certificate.forwarded_by() {
        principal = principal.with_attribute("forwarded_by", proxy.to_string());
    }
    principal
        .with_attribute("subject", &fields.subject)
        .with_attribute("san_dns", &fields.san_dns)
        .with_attribute("san_email", &fields.san_email)
        .with_attribute("san_uri", &fields.san_uri)
        .with_attribute("issuer", &fields.issuer)
        .with_attribute("serial", &fields.serial)
        .with_attribute("not_before", fields.not_before)
        .with_attribute("not_after", fields.not_after)
}

/// Why a certificate was refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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
    /// A listed user issuer's certificate the resolver matched to no user.
    #[error("the client certificate is no user's")]
    NoUser,
    /// A listed user issuer's certificate, and no resolver attached.
    #[error("the client certificate is a user's, and no certificate users resolver is configured")]
    NoResolver,
    /// The resolver failed: ask again after `retry_after`.
    #[error("the client certificate's user could not be resolved")]
    Unavailable { retry_after: Duration },
    /// A user issuer that is not a CA certificate jenny can anchor to.
    #[error("not a CA certificate: {0}")]
    Issuer(String),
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

    #[tokio::test]
    async fn a_spiffe_id_names_the_principal_and_every_field_is_an_attribute() {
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
            .await
            .unwrap();
        assert_eq!(principal.id(), "spiffe://cluster.local/ns/shop/sa/orders");
        assert_eq!(
            principal.kind(),
            jenny_core::domain::PrincipalKind::Certificate
        );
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

    #[tokio::test]
    async fn a_forwarded_certificate_authenticates_the_same_and_names_its_proxy() {
        let direct = issue(Some("orders"), vec![]);
        let proxy: std::net::IpAddr = "10.0.0.7".parse().unwrap();
        let forwarded = ClientCertificate::forwarded(direct.leaf().to_vec(), [], proxy);
        let config = CertificateAuthConfig::default();
        let (direct, forwarded) = (
            config.principal(&direct).await.unwrap(),
            config.principal(&forwarded).await.unwrap(),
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

    #[tokio::test]
    async fn without_a_uri_san_the_common_name_names_the_principal() {
        let certificate = issue(
            Some("billing"),
            vec![SanType::DnsName("billing.shop.svc".try_into().unwrap())],
        );
        let principal = CertificateAuthConfig::default()
            .principal(&certificate)
            .await
            .unwrap();
        assert_eq!(principal.id(), "billing");
        assert!(
            principal
                .attribute::<Vec<String>>("san_uri")
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn the_field_is_configurable_and_a_missing_one_is_refused() {
        let certificate = issue(
            Some("billing"),
            vec![SanType::DnsName("billing.shop.svc".try_into().unwrap())],
        );
        let by = async |field| {
            CertificateAuthConfig::default()
                .with_principal_id(field)
                .principal(&certificate)
                .await
        };
        assert_eq!(
            by(PrincipalIdField::DnsSan).await.unwrap().id(),
            "billing.shop.svc"
        );
        assert_eq!(
            by(PrincipalIdField::CommonName).await.unwrap().id(),
            "billing"
        );
        assert_eq!(
            by(PrincipalIdField::Subject).await.unwrap().id(),
            "CN=billing"
        );
        let err = by(PrincipalIdField::UriSan).await.unwrap_err();
        assert!(matches!(err, CertificateError::NoPrincipalId(_)));
        assert!(err.to_string().contains("uri_san"), "{err}");

        let anonymous = issue(None, vec![]);
        assert!(
            CertificateAuthConfig::default()
                .principal(&anonymous)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_leaf_outside_its_validity_period_is_refused_as_expired() {
        let mut params = CertificateParams::new(vec!["old.shop.svc".to_string()]).unwrap();
        params.distinguished_name.push(DnType::CommonName, "old");
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        let err = CertificateAuthConfig::default()
            .principal(&sign(params))
            .await
            .unwrap_err();
        assert!(matches!(err, CertificateError::Expired), "{err}");

        let mut params = CertificateParams::new(vec!["new.shop.svc".to_string()]).unwrap();
        params.not_before = rcgen::date_time_ymd(3000, 1, 1);
        params.not_after = rcgen::date_time_ymd(3001, 1, 1);
        let err = CertificateAuthConfig::default()
            .principal(&sign(params))
            .await
            .unwrap_err();
        assert!(matches!(err, CertificateError::Expired), "{err}");
    }

    #[tokio::test]
    async fn a_leaf_that_is_not_a_certificate_is_malformed() {
        let err = CertificateAuthConfig::default()
            .principal(&ClientCertificate::new(b"not der".to_vec(), []))
            .await
            .unwrap_err();
        assert!(matches!(err, CertificateError::Malformed(_)), "{err}");
    }

    #[test]
    fn the_field_reads_from_configuration() {
        let config: CertificateAuthConfig =
            serde_json::from_str(r#"{"principal_id": "dns_san"}"#).unwrap();
        assert_eq!(config.principal_id, PrincipalIdField::DnsSan);
        assert_eq!(
            serde_json::from_str::<CertificateAuthConfig>("{}")
                .unwrap()
                .principal_id,
            PrincipalIdField::default()
        );
        // The user issuers are files `jenny-server` reads, never a value here.
        assert!(serde_json::from_str::<CertificateAuthConfig>(r#"{"user_issuers": []}"#).is_err());
    }

    // Users' certificates (ADR-023 Decisions 6).

    use jenny_core::domain::PrincipalKind;
    use std::sync::Mutex;

    type Ca = rcgen::CertifiedIssuer<'static, KeyPair>;

    fn ca_params(name: &str) -> CertificateParams {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
    }

    fn root(name: &str) -> Ca {
        rcgen::CertifiedIssuer::self_signed(ca_params(name), KeyPair::generate().unwrap()).unwrap()
    }

    fn intermediate(name: &str, parent: &Ca) -> Ca {
        rcgen::CertifiedIssuer::signed_by(ca_params(name), KeyPair::generate().unwrap(), parent)
            .unwrap()
    }

    /// A person's leaf, `CN=<cn>` with an email SAN, issued by `by`.
    fn person(cn: &str, by: &Ca) -> Vec<u8> {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, cn);
        params.subject_alt_names = vec![SanType::Rfc822Name(
            format!("{cn}@people.example").try_into().unwrap(),
        )];
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&[0x02]));
        params
            .signed_by(&KeyPair::generate().unwrap(), by)
            .unwrap()
            .der()
            .to_vec()
    }

    /// Answers by the email SAN's local part, and records what it was asked.
    #[derive(Default)]
    struct Directory {
        answer: Mutex<Option<Result<(), DomainError>>>,
        asked: Mutex<Vec<String>>,
    }

    impl Directory {
        fn failing(error: DomainError) -> Arc<Self> {
            let directory = Self::default();
            *directory.answer.lock().unwrap() = Some(Err(error));
            Arc::new(directory)
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CertificateUsers for Directory {
        async fn user(
            &self,
            fields: &CertificateFields,
            certificate: &ClientCertificate,
        ) -> Result<Option<CertificateUser>, DomainError> {
            assert_eq!(
                CertificateFields::parse(certificate.leaf()).unwrap(),
                *fields
            );
            let email = fields.san_email.first().cloned().unwrap_or_default();
            self.asked.lock().unwrap().push(email.clone());
            if let Some(Err(e)) = self.answer.lock().unwrap().take() {
                return Err(e);
            }
            Ok(match email.split_once('@') {
                Some(("nobody", _)) | None => None,
                Some((local, _)) => Some(CertificateUser::new(format!("u-{local}"))),
            })
        }
    }

    fn listing(people: &Ca, users: Option<Arc<Directory>>) -> CertificateAuthConfig {
        let config = CertificateAuthConfig::default()
            .with_principal_id(PrincipalIdField::CommonName)
            .with_user_issuer(people.der().to_vec())
            .unwrap();
        match users {
            Some(users) => config.with_users(users),
            None => config,
        }
    }

    #[tokio::test]
    async fn a_listed_issuers_certificate_is_the_user_the_resolver_names() {
        let people = root("People CA");
        let directory = Arc::new(Directory::default());
        let config = listing(&people, Some(directory.clone()));
        let certificate = ClientCertificate::new(person("ada", &people), []);

        let principal = config.principal(&certificate).await.unwrap();
        assert_eq!(principal.kind(), PrincipalKind::User);
        assert!(!principal.is_certificate());
        assert_eq!(principal.id(), "u-ada");
        assert_eq!(principal.subject(), "User[u-ada]");
        assert_eq!(directory.asked(), ["ada@people.example"]);
        // The certificate's attributes, and the same credential as a machine's.
        assert_eq!(
            principal.attribute::<String>("subject").as_deref(),
            Some("CN=ada")
        );
        assert_eq!(
            principal.attribute::<Vec<String>>("san_email").unwrap(),
            ["ada@people.example"]
        );
        let issuer = principal.attribute::<String>("issuer").unwrap();
        assert!(issuer.contains("CN=People CA"), "{issuer}");
        assert_eq!(
            principal.attribute::<String>("serial").as_deref(),
            Some("02")
        );
        let credential = principal.credential().unwrap();
        assert_eq!(credential.kind(), CredentialKind::Certificate);
        assert_eq!(credential.id(), Some(format!("{issuer}/02").as_str()));
        assert_eq!(
            credential.expires_at().map(|at| at.timestamp() as u64),
            principal.attribute::<u64>("not_after")
        );

        // Forwarded by a proxy, the same user, with `forwarded_by`.
        let proxy: std::net::IpAddr = "10.0.0.7".parse().unwrap();
        let forwarded = ClientCertificate::forwarded(certificate.leaf().to_vec(), [], proxy);
        let principal = config.principal(&forwarded).await.unwrap();
        assert_eq!(principal.id(), "u-ada");
        assert_eq!(
            principal.attribute::<String>("forwarded_by").as_deref(),
            Some("10.0.0.7")
        );
    }

    #[tokio::test]
    async fn no_user_or_no_resolver_is_a_refusal_never_a_machine_certificate() {
        let people = root("People CA");
        let nobody = ClientCertificate::new(person("nobody", &people), []);
        let err = listing(&people, Some(Arc::new(Directory::default())))
            .principal(&nobody)
            .await
            .unwrap_err();
        assert!(matches!(err, CertificateError::NoUser), "{err}");

        let ada = ClientCertificate::new(person("ada", &people), []);
        let err = listing(&people, None).principal(&ada).await.unwrap_err();
        assert!(matches!(err, CertificateError::NoResolver), "{err}");
        assert!(
            err.to_string().contains("no certificate users resolver"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_failing_resolver_is_unavailable_with_its_retry_after_or_five_seconds() {
        let people = root("People CA");
        let ada = ClientCertificate::new(person("ada", &people), []);
        let refused = async |error| {
            listing(&people, Some(Directory::failing(error)))
                .principal(&ada)
                .await
                .unwrap_err()
        };
        let err = refused(DomainError::unavailable(
            "directory down",
            Duration::from_secs(30),
        ))
        .await;
        assert!(
            matches!(err, CertificateError::Unavailable { retry_after } if retry_after == Duration::from_secs(30)),
            "{err}"
        );
        let err = refused(DomainError::internal("directory broken")).await;
        assert!(
            matches!(err, CertificateError::Unavailable { retry_after } if retry_after == RESOLVER_RETRY_AFTER),
            "{err}"
        );
        assert_eq!(RESOLVER_RETRY_AFTER, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn another_cas_certificate_is_a_machine_with_or_without_listed_issuers() {
        let people = root("People CA");
        let machines = root("Machine CA");
        let directory = Arc::new(Directory::default());
        let certificate = ClientCertificate::new(person("ada", &machines), []);
        for config in [
            listing(&people, Some(directory.clone())),
            CertificateAuthConfig::default().with_principal_id(PrincipalIdField::CommonName),
        ] {
            let principal = config.principal(&certificate).await.unwrap();
            assert_eq!(principal.kind(), PrincipalKind::Certificate);
            assert_eq!(principal.id(), "ada");
            assert_eq!(principal.subject(), "Certificate[ada]");
        }
        assert!(directory.asked().is_empty(), "never asked about a machine");
    }

    #[tokio::test]
    async fn an_issuer_of_the_same_name_with_another_key_is_not_the_listed_one() {
        let people = root("People CA");
        let impostor = root("People CA");
        let directory = Arc::new(Directory::default());
        let forged = person("ada", &impostor);
        let issuer = |der: &[u8]| CertificateFields::parse(der).unwrap().issuer;
        assert_eq!(issuer(&forged), issuer(&person("ada", &people)));
        let principal = listing(&people, Some(directory.clone()))
            .principal(&ClientCertificate::new(forged, []))
            .await
            .unwrap();
        assert_eq!(principal.kind(), PrincipalKind::Certificate);
        assert!(directory.asked().is_empty());
    }

    #[tokio::test]
    async fn a_leaf_of_a_listed_issuers_intermediate_is_a_users_with_or_without_it_sent() {
        let people = root("People CA");
        let team = intermediate("People Team CA", &people);
        let leaf = person("ada", &team);

        // The root listed: the leaf verifies only with the intermediate it came with.
        let by_root = listing(&people, Some(Arc::new(Directory::default())));
        let with = ClientCertificate::new(leaf.clone(), [team.der().to_vec()]);
        let principal = by_root.principal(&with).await.unwrap();
        assert_eq!(principal.kind(), PrincipalKind::User);
        assert_eq!(principal.id(), "u-ada");
        let without = ClientCertificate::new(leaf.clone(), []);
        let principal = by_root.principal(&without).await.unwrap();
        assert_eq!(
            principal.kind(),
            PrincipalKind::Certificate,
            "no path to the root"
        );

        // The intermediate listed, as for a proxy that forwards the leaf alone.
        let by_intermediate = listing(&team, Some(Arc::new(Directory::default())));
        for certificate in [&with, &without] {
            let principal = by_intermediate.principal(certificate).await.unwrap();
            assert_eq!(principal.kind(), PrincipalKind::User);
            assert_eq!(principal.id(), "u-ada");
        }
    }

    #[tokio::test]
    async fn an_expired_leaf_of_a_listed_issuer_is_refused_as_expired() {
        let people = root("People CA");
        let directory = Arc::new(Directory::default());
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, "old");
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        let old = params
            .signed_by(&KeyPair::generate().unwrap(), &people)
            .unwrap();
        let err = listing(&people, Some(directory.clone()))
            .principal(&ClientCertificate::new(old.der().to_vec(), []))
            .await
            .unwrap_err();
        assert!(matches!(err, CertificateError::Expired), "{err}");
        assert!(directory.asked().is_empty());
    }

    #[test]
    fn a_user_issuer_must_be_a_certificate() {
        let err = CertificateAuthConfig::default()
            .with_user_issuer(b"not der".to_vec())
            .unwrap_err();
        assert!(matches!(err, CertificateError::Issuer(_)), "{err}");
        let people = root("People CA");
        let config = CertificateAuthConfig::default()
            .with_user_issuer(people.der().to_vec())
            .unwrap();
        assert_eq!(config.user_issuers(), 1);
        assert!(format!("{config:?}").contains("user_issuers: 1"));
    }
}
