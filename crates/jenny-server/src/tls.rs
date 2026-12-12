//! TLS termination and client certificates (ADR-023).
//!
//! `server.tls` (and `server.management.tls`) turns a listener into an HTTPS one:
//!
//! ```yaml
//! server:
//!   tls:
//!     cert: /etc/tls/tls.crt        # PEM: the certificate, then its intermediates
//!     key: /etc/tls/tls.key         # PEM: PKCS#8, PKCS#1 or SEC1
//!     client_ca: /etc/tls/ca.crt    # PEM: the CAs client certificates must chain to
//!     client_auth: required         # none (default) | optional | required
//!     crls: [/etc/tls/ca.crl]       # PEM or DER; refused certificates
//!     refresh_interval: 10          # seconds between looks at the files
//! ```
//!
//! TLS is rustls, with the process's default crypto provider if one is installed and
//! aws-lc-rs otherwise, which prefers the post-quantum X25519MLKEM768 key exchange.
//! TLS 1.2 is the minimum, and ALPN offers `h2` and `http/1.1`.
//!
//! - `none`: no client certificate is asked for.
//! - `optional`: one is asked for; a connection without one is served anonymously, and
//!   one that presents a certificate `client_ca` does not verify is refused.
//! - `required`: a connection without a certificate that verifies is refused during the
//!   handshake, before any request.
//!
//! With `crls`, a certificate a CRL lists is refused. Every certificate of the chain
//! below the trust anchor needs its issuer's CRL among them, or it is refused as of
//! unknown status; a CRL past its `nextUpdate` is still used.
//!
//! A verified chain becomes a [`ClientCertificate`] in the extensions of every request
//! on its connection, which `jenny-rest`'s `Authentication` hands to the authenticator
//! as `Credentials::Certificate` when the request has no `Authorization` header (that
//! header wins). `jenny-security` turns it into a principal
//! (`AuthenticationConfig::with_certificates_enabled`). An authenticator that does not
//! accept certificates refuses them like any other credential it does not know: behind
//! `Authentication::optional` too, a client that presents a certificate and no header
//! is then answered 401, never served anonymously.
//!
//! The files are looked at every `refresh_interval` seconds (their modification time and
//! length, following symlinks, so a Kubernetes secret mount swapping its `..data` link
//! counts), the way the NATS credential watcher does (ADR-031). When they changed, they
//! are loaded again, and new connections get the new configuration; open ones keep
//! theirs. So a CRL or a CA reloaded applies to new connections only: a certificate
//! revoked while its connection is open keeps it (HTTP/2 and keep-alive connections can
//! live long), though `jenny-security` refuses a leaf past its `notAfter` on every
//! request. A change that does not load (a half-written file, a key that does not belong
//! to the certificate) keeps the previous configuration and logs an error, once per
//! change. At startup, a configuration that does not load stops the service.

use std::convert::Infallible;
use std::future::{Ready, ready};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwap;
use axum::Router;
use axum::extract::Request;
use axum::response::Response;
use axum::serve::{IncomingStream, Listener};
use jenny_core::domain::ClientCertificate;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use serde::Deserialize;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tower::Service;
use tracing::{debug, error, info, warn};

/// Default seconds between looks at the certificate files.
pub const DEFAULT_REFRESH_INTERVAL_SECONDS: u64 = 10;
/// How long a client may take to finish its handshake before it is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections in their handshake, or waiting to be served, at once.
const MAX_HANDSHAKES: usize = 1024;
/// Handshaken connections waiting for the server to pick them up.
const ACCEPTED_BACKLOG: usize = 128;

/// `server.tls` or `server.management.tls`: serve HTTPS, and maybe ask for client
/// certificates. See the [module](self).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    /// The server's certificate chain, PEM: the leaf first, then its intermediates.
    pub cert: PathBuf,
    /// The certificate's private key, PEM.
    pub key: PathBuf,
    /// The CAs a client certificate must chain to, PEM. Needed by `optional` and
    /// `required`.
    #[serde(default)]
    pub client_ca: Option<PathBuf>,
    #[serde(default)]
    pub client_auth: ClientAuth,
    /// Certificate revocation lists, PEM or DER, for the client certificates. Needs
    /// `client_ca`.
    #[serde(default)]
    pub crls: Vec<PathBuf>,
    /// Seconds between looks at the files above; at least 1.
    #[serde(default = "default_refresh_interval")]
    pub refresh_interval: u64,
}

fn default_refresh_interval() -> u64 {
    DEFAULT_REFRESH_INTERVAL_SECONDS
}

/// Whether a listener asks for client certificates.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuth {
    /// No client certificate is asked for.
    #[default]
    None,
    /// Asked for; a connection without one is served anonymously.
    Optional,
    /// A connection without one that verifies is refused.
    Required,
}

impl TlsConfig {
    /// A configuration serving `cert` with `key`, asking for no client certificate.
    pub fn new(cert: impl Into<PathBuf>, key: impl Into<PathBuf>) -> Self {
        Self {
            cert: cert.into(),
            key: key.into(),
            client_ca: None,
            client_auth: ClientAuth::None,
            crls: Vec::new(),
            refresh_interval: DEFAULT_REFRESH_INTERVAL_SECONDS,
        }
    }

    /// What is wrong with the settings themselves, before any file is read.
    fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.client_auth != ClientAuth::None && self.client_ca.is_none() {
            problems.push(format!(
                "`client_auth: {}` needs `client_ca`",
                match self.client_auth {
                    ClientAuth::Optional => "optional",
                    _ => "required",
                }
            ));
        }
        if !self.crls.is_empty() && self.client_ca.is_none() {
            problems.push("`crls` needs `client_ca`".to_string());
        }
        if self.refresh_interval == 0 {
            problems.push("`refresh_interval` must be at least 1 (seconds)".to_string());
        }
        problems
    }

    fn paths(&self) -> Vec<&Path> {
        let mut paths = vec![self.cert.as_path(), self.key.as_path()];
        paths.extend(self.client_ca.as_deref());
        paths.extend(self.crls.iter().map(PathBuf::as_path));
        paths
    }

    /// The files' modification times and lengths, `None` for one that cannot be read.
    async fn fingerprint(&self) -> Fingerprint {
        let mut fingerprint = Vec::new();
        for path in self.paths() {
            // `metadata` follows symlinks: a swapped `..data` link shows up here.
            let metadata = tokio::fs::metadata(path).await.ok();
            fingerprint.push(
                metadata.and_then(|metadata| Some((metadata.modified().ok()?, metadata.len()))),
            );
        }
        fingerprint
    }

    /// Read the files and build the rustls configuration.
    ///
    /// Each configuration gets a session cache of its own, so a session resumed after a
    /// reload was made under the reloaded CRLs and CA: never share one across reloads.
    async fn load(&self, provider: &Arc<CryptoProvider>) -> Result<Arc<ServerConfig>, String> {
        let provider = provider.clone();
        let chain = certificates(&self.cert).await?;
        let key = private_key(&self.key).await?;
        let builder = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|e| format!("the crypto provider: {e}"))?;
        let builder = match (self.client_auth, &self.client_ca) {
            (ClientAuth::None, _) => builder.with_no_client_auth(),
            (_, None) => return Err("`client_auth` needs `client_ca`".to_string()),
            (client_auth, Some(client_ca)) => {
                let mut roots = RootCertStore::empty();
                for certificate in certificates(client_ca).await? {
                    roots.add(certificate).map_err(|e| {
                        format!("`{}` is not a CA certificate: {e}", client_ca.display())
                    })?;
                }
                let mut crls = Vec::new();
                for path in &self.crls {
                    crls.extend(revocation_lists(path).await?);
                }
                let mut verifier =
                    WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                        .with_crls(crls);
                if client_auth == ClientAuth::Optional {
                    verifier = verifier.allow_unauthenticated();
                }
                let verifier = verifier
                    .build()
                    .map_err(|e| format!("the client verifier: {e}"))?;
                builder.with_client_cert_verifier(verifier)
            }
        };
        let mut config = builder.with_single_cert(chain, key).map_err(|e| {
            format!(
                "the key `{}` does not belong to the certificate `{}`: {e}",
                self.key.display(),
                self.cert.display()
            )
        })?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

/// What the files looked like: modification time and length, per file.
type Fingerprint = Vec<Option<(SystemTime, u64)>>;

/// The provider to build with: the process default, else aws-lc-rs. Resolved once per
/// listener, so a provider installed later does not change it at a reload.
fn provider() -> Arc<CryptoProvider> {
    CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
}

async fn read(path: &Path) -> Result<Vec<u8>, String> {
    tokio::fs::read(path)
        .await
        .map_err(|e| format!("reading `{}`: {e}", path.display()))
}

/// Every certificate in a PEM file; at least one, and no section cut short.
async fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let bytes = read(path).await?;
    let certificates = CertificateDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("`{}` is not a PEM certificate: {e}", path.display()))?;
    if certificates.is_empty() {
        return Err(format!("`{}` holds no certificate", path.display()));
    }
    Ok(certificates)
}

async fn private_key(path: &Path) -> Result<PrivateKeyDer<'static>, String> {
    let bytes = read(path).await?;
    PrivateKeyDer::from_pem_slice(&bytes)
        .map_err(|e| format!("`{}` holds no private key: {e}", path.display()))
}

/// The CRLs of a PEM file, or the file itself as one DER CRL.
async fn revocation_lists(
    path: &Path,
) -> Result<Vec<CertificateRevocationListDer<'static>>, String> {
    let bytes = read(path).await?;
    let pem = CertificateRevocationListDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("`{}` is not a PEM CRL: {e}", path.display()))?;
    if !pem.is_empty() {
        return Ok(pem);
    }
    if bytes.first() == Some(&0x30) {
        return Ok(vec![CertificateRevocationListDer::from(bytes)]);
    }
    Err(format!("`{}` holds no CRL", path.display()))
}

/// A loaded TLS configuration, swapped when its files change.
pub(crate) struct Tls {
    section: &'static str,
    config: TlsConfig,
    live: Arc<ArcSwap<ServerConfig>>,
    applied: Fingerprint,
    provider: Arc<CryptoProvider>,
}

impl Tls {
    /// Check and load `config`, the section named `section`; an error names both.
    pub(crate) async fn load(section: &'static str, config: &TlsConfig) -> anyhow::Result<Self> {
        let problems = config.problems();
        if !problems.is_empty() {
            anyhow::bail!("`{section}`: {}", problems.join("; "));
        }
        if config.client_auth == ClientAuth::None && config.client_ca.is_some() {
            warn!(
                section,
                "`client_ca` is set but `client_auth` is `none`: no client certificate is \
                 asked for"
            );
        }
        // Before reading, so a file written in between is seen as a change.
        let applied = config.fingerprint().await;
        let provider = provider();
        let loaded = config
            .load(&provider)
            .await
            .map_err(|why| anyhow::anyhow!("`{section}`: {why}"))?;
        Ok(Self {
            section,
            config: config.clone(),
            live: Arc::new(ArcSwap::new(loaded)),
            applied,
            provider,
        })
    }

    /// Serve TLS on `tcp`, and watch the files while the listener lives.
    pub(crate) fn listen(self, tcp: TcpListener) -> std::io::Result<TlsListener> {
        let local = tcp.local_addr()?;
        let (sender, incoming) = mpsc::channel(ACCEPTED_BACKLOG);
        let accepting = tokio::spawn(accept(tcp, self.live.clone(), sender));
        let watching = tokio::spawn(self.watch());
        Ok(TlsListener {
            local,
            incoming,
            _tasks: [AbortOnDrop(accepting), AbortOnDrop(watching)],
        })
    }

    /// Look at the files every `refresh_interval`, and swap in what loads.
    async fn watch(mut self) {
        let mut ticks = tokio::time::interval(Duration::from_secs(self.config.refresh_interval));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick is immediate, and the files were just read.
        ticks.tick().await;
        let mut failed: Option<Fingerprint> = None;
        loop {
            ticks.tick().await;
            self.look(&mut failed).await;
        }
    }

    /// One look: reload if the files changed since they were last applied or refused.
    async fn look(&mut self, failed: &mut Option<Fingerprint>) {
        let now = self.config.fingerprint().await;
        if now == self.applied || failed.as_ref() == Some(&now) {
            return;
        }
        match self.config.load(&self.provider).await {
            Ok(config) => {
                self.live.store(config);
                // The fingerprint from before the load: a file written while it read them
                // is seen as a change at the next look, at worst one reload too many.
                self.applied = now;
                *failed = None;
                info!(
                    section = self.section,
                    "TLS files changed; new connections use the reloaded configuration"
                );
            }
            Err(why) => {
                error!(
                    section = self.section,
                    reason = why,
                    "TLS files changed but do not load; keeping the previous configuration"
                );
                *failed = Some(now);
            }
        }
    }
}

/// Accept TCP connections and finish their handshakes beside each other, so a slow
/// client holds up no one else. At most [`MAX_HANDSHAKES`] connections are between
/// `accept` and `serve` at once; past that, accepting waits.
async fn accept(
    tcp: TcpListener,
    live: Arc<ArcSwap<ServerConfig>>,
    accepted: mpsc::Sender<(TlsStream<TcpStream>, SocketAddr)>,
) {
    let permits = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    // Dropped with this task, which aborts the handshakes still running.
    let mut handshakes = JoinSet::new();
    loop {
        while handshakes.try_join_next().is_some() {}
        let Ok(permit) = permits.clone().acquire_owned().await else {
            return;
        };
        match tcp.accept().await {
            Ok((stream, peer)) => {
                // Before the handshake, so its flights are not held back by Nagle either.
                crate::server::no_delay(&stream);
                let acceptor = TlsAcceptor::from(live.load_full());
                let accepted = accepted.clone();
                handshakes.spawn(async move {
                    // Held until the connection is handed over or dropped.
                    let _permit = permit;
                    // One deadline for the handshake and the handover both.
                    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
                    match tokio::time::timeout_at(deadline, acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => {
                            if tokio::time::timeout_at(deadline, accepted.send((tls, peer)))
                                .await
                                .is_err()
                            {
                                debug!(%peer, "not served in time after its TLS handshake");
                            }
                        }
                        Ok(Err(e)) => debug!(%peer, error = %e, "TLS handshake refused"),
                        Err(_) => debug!(%peer, "TLS handshake timed out"),
                    }
                });
            }
            Err(e) if is_connection_error(&e) => {}
            Err(e) => {
                // What axum does for a plain listener: out of file descriptors, say.
                error!(error = %e, "accepting a TCP connection");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

fn is_connection_error(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        e.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    )
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A listener whose connections have finished their TLS handshake. Dropping it stops
/// accepting, aborts the handshakes in progress and stops watching the files.
pub(crate) struct TlsListener {
    local: SocketAddr,
    incoming: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    _tasks: [AbortOnDrop; 2],
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.incoming.recv().await {
            Some(connection) => connection,
            // The accepting task is gone, which only dropping this listener does.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local)
    }
}

/// Makes, per TLS connection, a router that puts the connection's verified client
/// certificate into every request's extensions.
#[derive(Clone)]
pub(crate) struct WithClientCertificates(pub(crate) Router);

impl<'a> Service<IncomingStream<'a, TlsListener>> for WithClientCertificates {
    type Response = ConnectionRouter;
    type Error = Infallible;
    type Future = Ready<Result<ConnectionRouter, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, stream: IncomingStream<'a, TlsListener>) -> Self::Future {
        // Only what the client verifier accepted: a chain that did not verify ended the
        // handshake before this connection existed.
        let certificate = stream
            .io()
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.split_first())
            .map(|(leaf, intermediates)| {
                ClientCertificate::new(leaf.to_vec(), intermediates.iter().map(|c| c.to_vec()))
            });
        ready(Ok(ConnectionRouter {
            router: self.0.clone(),
            certificate,
            peer: *stream.remote_addr(),
        }))
    }
}

/// The router of one TLS connection.
#[derive(Clone)]
pub(crate) struct ConnectionRouter {
    router: Router,
    certificate: Option<ClientCertificate>,
    /// The TCP peer, as `ConnectInfo` (`server.forwarded_client_cert`).
    peer: SocketAddr,
}

impl Service<Request> for ConnectionRouter {
    type Response = Response;
    type Error = Infallible;
    type Future = <Router as Service<Request>>::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        <Router as Service<Request>>::poll_ready(&mut self.router, cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(self.peer));
        // Replaces anything else of the type, though nothing before this could add one.
        match &self.certificate {
            Some(certificate) => {
                request.extensions_mut().insert(certificate.clone());
            }
            None => {
                request.extensions_mut().remove::<ClientCertificate>();
            }
        }
        self.router.call(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_auth_needs_a_client_ca_and_crls_do_too() {
        let mut config = TlsConfig::new("tls.crt", "tls.key");
        assert!(config.problems().is_empty());
        config.client_auth = ClientAuth::Required;
        assert_eq!(
            config.problems(),
            ["`client_auth: required` needs `client_ca`"]
        );
        config.client_auth = ClientAuth::Optional;
        config.crls = vec!["ca.crl".into()];
        config.refresh_interval = 0;
        assert_eq!(config.problems().len(), 3, "{:?}", config.problems());
        config.client_ca = Some("ca.crt".into());
        config.refresh_interval = 1;
        assert!(config.problems().is_empty());
    }

    #[test]
    fn the_section_reads_with_its_defaults_and_refuses_unknown_keys() {
        let config: TlsConfig =
            serde_json::from_str(r#"{"cert": "a.crt", "key": "a.key"}"#).unwrap();
        assert_eq!(config, TlsConfig::new("a.crt", "a.key"));
        let config: TlsConfig = serde_json::from_str(
            r#"{"cert": "a", "key": "b", "client_ca": "c", "client_auth": "optional", "crls": ["d"]}"#,
        )
        .unwrap();
        assert_eq!(config.client_auth, ClientAuth::Optional);
        assert_eq!(config.crls, [PathBuf::from("d")]);
        // A typo must not leave client authentication off.
        assert!(
            serde_json::from_str::<TlsConfig>(
                r#"{"cert": "a", "key": "b", "client-auth": "required"}"#
            )
            .is_err()
        );
    }
}
