//! TLS termination and client certificates (ADR-023, 4/5), against real listeners on
//! port 0 with certificates, CAs and CRLs made in-process.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo};
use jenny_core::domain::ClientCertificate;
use jenny_rest::{RestAdapter, Routes};
use jenny_server::{ConfigSource, JennyServer, ServerArgs, ServerParts};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateRevocationListParams, CertifiedIssuer,
    DistinguishedName, DnType, IsCa, KeyIdMethod, KeyPair, KeyUsagePurpose, RevokedCertParams,
    SanType, SerialNumber,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// A CA that issues server and client certificates and CRLs.
struct Ca(CertifiedIssuer<'static, KeyPair>);

/// A certificate and its key, as PEM.
struct Issued {
    cert: String,
    key: String,
}

impl Ca {
    fn new(name: &str) -> Self {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        Self(CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap())
    }

    fn pem(&self) -> String {
        self.0.pem()
    }

    fn issue(&self, params: CertificateParams) -> Issued {
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.0).unwrap();
        Issued {
            cert: cert.pem(),
            key: key.serialize_pem(),
        }
    }

    fn server(&self) -> Issued {
        self.issue(CertificateParams::new(vec!["localhost".to_string()]).unwrap())
    }

    /// A client certificate named `cn`, with a URI SAN if given, and serial `serial`.
    fn client(&self, cn: &str, uri: Option<&str>, serial: u64) -> Issued {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, cn);
        params.subject_alt_names = uri
            .map(|uri| SanType::URI(uri.try_into().unwrap()))
            .into_iter()
            .collect();
        params.serial_number = Some(SerialNumber::from(serial));
        self.issue(params)
    }

    /// A CRL revoking `serials`.
    fn crl(&self, serials: &[u64]) -> String {
        CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2020, 1, 1),
            next_update: rcgen::date_time_ymd(2100, 1, 1),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: serials
                .iter()
                .map(|serial| RevokedCertParams {
                    serial_number: SerialNumber::from(*serial),
                    revocation_time: rcgen::date_time_ymd(2021, 1, 1),
                    reason_code: None,
                    invalidity_date: None,
                })
                .collect(),
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&self.0)
        .unwrap()
        .pem()
        .unwrap()
    }
}

/// Write `contents` to `path` the way a secret mount rotates: a new file renamed over
/// the old one.
fn put(path: &Path, contents: &str) {
    let next = path.with_extension("next");
    std::fs::write(&next, contents).unwrap();
    std::fs::rename(&next, path).unwrap();
}

/// The server's files in a directory of their own: `server.crt`, `server.key`, and with
/// a client CA `ca.crt`.
struct Files {
    dir: tempfile::TempDir,
}

impl Files {
    fn new(server_ca: &Ca, client_ca: Option<&Ca>) -> Self {
        let files = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        files.serve(&server_ca.server());
        if let Some(ca) = client_ca {
            put(&files.path("ca.crt"), &ca.pem());
        }
        files
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn serve(&self, issued: &Issued) {
        put(&self.path("server.key"), &issued.key);
        put(&self.path("server.crt"), &issued.cert);
    }

    /// The `tls:` block, indented for `server:`, with `extra` lines inside it.
    fn yaml(&self, extra: &str) -> String {
        let mut yaml = format!(
            "    cert: {}\n    key: {}\n    refresh_interval: 1\n",
            self.path("server.crt").display(),
            self.path("server.key").display()
        );
        for line in extra.lines() {
            yaml.push_str(&format!("    {line}\n"));
        }
        yaml
    }

    fn client_ca(&self) -> String {
        format!("client_ca: {}", self.path("ca.crt").display())
    }
}

fn server(yaml: &str, routes: Routes) -> anyhow::Result<JennyServer> {
    let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
    std::fs::write(file.path(), yaml).unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(file.path().to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_TLS_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("tls-test", "1.0.0"),
    )?
    .register(RestAdapter::new("tls-test")?.mount(routes)?)
}

/// `/api/peer` answers whether the request carried a client certificate.
fn peer_routes() -> Routes {
    Routes::new("peer").get(
        "/peer",
        |certificate: Option<Extension<ClientCertificate>>| async move {
            match certificate {
                Some(_) => "certificate",
                None => "anonymous",
            }
        },
    )
}

async fn bind(tls: &str, routes: Routes) -> ServerParts {
    server(&format!("server:\n  tls:\n{tls}"), routes)
        .unwrap()
        .bind()
        .await
        .unwrap()
}

/// What a request over TLS found.
#[derive(Debug)]
struct Answer {
    status: u16,
    body: String,
    alpn: Option<Vec<u8>>,
    /// The leaf the server presented, as DER.
    served: Vec<u8>,
}

/// `GET path` over TLS, trusting `trust`, presenting `client` if given and offering
/// `alpn`. A refused handshake (or, under TLS 1.3, the alert that follows it) is `Err`.
async fn get(
    addr: SocketAddr,
    path: &str,
    trust: &Ca,
    client: Option<&Issued>,
    alpn: &[&[u8]],
) -> Result<Answer, String> {
    let tls = connect(addr, trust, client, alpn).await?;
    let (_, connection) = tls.get_ref();
    let alpn = connection.alpn_protocol().map(<[u8]>::to_vec);
    let served = connection.peer_certificates().unwrap()[0].to_vec();

    let io = TokioIo::new(tls);
    let response = if alpn.as_deref() == Some(b"h2") {
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
                .await
                .map_err(|e| chain(&e))?;
        tokio::spawn(connection);
        sender.send_request(request(path)).await
    } else {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| chain(&e))?;
        tokio::spawn(connection);
        sender.send_request(request(path)).await
    }
    .map_err(|e| chain(&e))?;
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|e| chain(&e))?
        .to_bytes();
    Ok(Answer {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
        alpn,
        served,
    })
}

fn request(path: &str) -> hyper::Request<Empty<Bytes>> {
    hyper::Request::get(format!("https://localhost{path}"))
        .header(hyper::header::HOST, "localhost")
        .body(Empty::<Bytes>::new())
        .unwrap()
}

/// A TLS connection, handshaken.
async fn connect(
    addr: SocketAddr,
    trust: &Ca,
    client: Option<&Issued>,
    alpn: &[&[u8]],
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(trust.pem().as_bytes()).unwrap())
        .unwrap();
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
    let mut config = match client {
        Some(issued) => builder
            .with_client_auth_cert(
                vec![CertificateDer::from_pem_slice(issued.cert.as_bytes()).unwrap()],
                PrivateKeyDer::from_pem_slice(issued.key.as_bytes()).unwrap(),
            )
            .unwrap(),
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let tcp = TcpStream::connect(addr).await.map_err(|e| chain(&e))?;
    TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .map_err(|e| chain(&e))
}

/// An HTTP/1.1 connection over TLS, kept open for several requests.
async fn keep_alive(
    addr: SocketAddr,
    trust: &Ca,
) -> hyper::client::conn::http1::SendRequest<Empty<Bytes>> {
    let tls = connect(addr, trust, None, &[b"http/1.1"]).await.unwrap();
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(connection);
    sender
}

/// An error with its sources, where hyper keeps the TLS alert.
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

fn der(pem: &str) -> Vec<u8> {
    CertificateDer::from_pem_slice(pem.as_bytes())
        .unwrap()
        .to_vec()
}

#[tokio::test]
async fn https_is_served_over_h2_and_http1_by_alpn() {
    let ca = Ca::new("server CA");
    let files = Files::new(&ca, None);
    let parts = bind(&files.yaml(""), peer_routes()).await;
    let addr = parts.local_addr().unwrap();
    let handle = parts.handle();
    let serving = tokio::spawn(parts.serve());

    let h2 = get(addr, "/api/peer", &ca, None, &[b"h2", b"http/1.1"])
        .await
        .unwrap();
    assert_eq!((h2.status, h2.body.as_str()), (200, "anonymous"));
    assert_eq!(h2.alpn.as_deref(), Some(&b"h2"[..]));
    let h1 = get(addr, "/api/peer", &ca, None, &[b"http/1.1"])
        .await
        .unwrap();
    assert_eq!(h1.status, 200);
    assert_eq!(h1.alpn.as_deref(), Some(&b"http/1.1"[..]));
    // Without ALPN, HTTP/1.1.
    assert_eq!(
        get(addr, "/api/peer", &ca, None, &[]).await.unwrap().status,
        200
    );
    // The framework's endpoints are on the same TLS listener.
    let ready = get(addr, "/j/health/ready", &ca, None, &[]).await.unwrap();
    assert_eq!(ready.status, 200);

    // A client that does not trust the server's CA gives up.
    assert!(
        get(addr, "/api/peer", &Ca::new("other"), None, &[])
            .await
            .is_err()
    );

    // Shutting down drains and closes the TLS listener like a plain one.
    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
    assert!(
        TcpStream::connect(addr).await.is_err(),
        "the listener is closed"
    );
}

#[tokio::test]
async fn required_refuses_no_certificate_and_one_of_another_ca() {
    let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
    let files = Files::new(&server_ca, Some(&client_ca));
    let parts = bind(
        &files.yaml(&format!("{}\nclient_auth: required", files.client_ca())),
        peer_routes(),
    )
    .await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());

    let err = get(addr, "/api/peer", &server_ca, None, &[])
        .await
        .unwrap_err();
    assert!(err.to_lowercase().contains("certificate"), "{err}");
    let stranger = Ca::new("client CA").client("mallory", None, 7);
    assert!(
        get(addr, "/api/peer", &server_ca, Some(&stranger), &[])
            .await
            .is_err()
    );

    let ok = get(
        addr,
        "/api/peer",
        &server_ca,
        Some(&client_ca.client("orders", None, 1)),
        &[b"h2"],
    )
    .await
    .unwrap();
    assert_eq!((ok.status, ok.body.as_str()), (200, "certificate"));
}

#[tokio::test]
async fn optional_serves_both_and_refuses_a_certificate_that_does_not_verify() {
    let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
    let files = Files::new(&server_ca, Some(&client_ca));
    let parts = bind(
        &files.yaml(&format!("{}\nclient_auth: optional", files.client_ca())),
        peer_routes(),
    )
    .await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());

    let anonymous = get(addr, "/api/peer", &server_ca, None, &[]).await.unwrap();
    assert_eq!(anonymous.body, "anonymous");
    let client = client_ca.client("orders", None, 1);
    let with = get(addr, "/api/peer", &server_ca, Some(&client), &[])
        .await
        .unwrap();
    assert_eq!(with.body, "certificate");
    let stranger = Ca::new("client CA").client("mallory", None, 7);
    assert!(
        get(addr, "/api/peer", &server_ca, Some(&stranger), &[])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_certificate_a_crl_lists_is_refused() {
    let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
    let files = Files::new(&server_ca, Some(&client_ca));
    put(&files.path("ca.crl"), &client_ca.crl(&[13]));
    let parts = bind(
        &files.yaml(&format!(
            "{}\nclient_auth: required\ncrls: [{}]",
            files.client_ca(),
            files.path("ca.crl").display()
        )),
        peer_routes(),
    )
    .await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());

    let revoked = client_ca.client("revoked", None, 13);
    let err = get(addr, "/api/peer", &server_ca, Some(&revoked), &[])
        .await
        .unwrap_err();
    assert!(err.to_lowercase().contains("revoked"), "{err}");
    let fine = client_ca.client("fine", None, 14);
    let ok = get(addr, "/api/peer", &server_ca, Some(&fine), &[])
        .await
        .unwrap();
    assert_eq!(ok.body, "certificate");
}

/// Ask until `check` holds, for at most ten seconds.
async fn eventually(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..100 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not within ten seconds");
}

#[tokio::test]
async fn rotated_files_switch_the_served_certificate_and_broken_ones_keep_the_old() {
    let ca = Ca::new("server CA");
    let files = Files::new(&ca, None);
    let parts = bind(&files.yaml(""), peer_routes()).await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());
    let first = std::fs::read_to_string(files.path("server.crt")).unwrap();
    assert_eq!(
        get(addr, "/api/peer", &ca, None, &[]).await.unwrap().served,
        der(&first)
    );

    // Rotated, by a new CA even: new connections get the new certificate, on the same
    // listener.
    let next_ca = Ca::new("next server CA");
    let next = next_ca.server();
    files.serve(&next);
    eventually(async || {
        matches!(
            get(addr, "/api/peer", &next_ca, None, &[]).await,
            Ok(answer) if answer.served == der(&next.cert)
        )
    })
    .await;

    // A half-written certificate does not load: the previous configuration stays.
    put(&files.path("server.crt"), &next.cert[..next.cert.len() / 2]);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let kept = get(addr, "/api/peer", &next_ca, None, &[]).await.unwrap();
    assert_eq!(kept.served, der(&next.cert));
    // A key of another certificate does not either.
    let third = next_ca.server();
    put(&files.path("server.crt"), &third.cert);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let kept = get(addr, "/api/peer", &next_ca, None, &[]).await.unwrap();
    assert_eq!(kept.served, der(&next.cert), "the key does not match yet");

    // Complete again: loaded.
    put(&files.path("server.key"), &third.key);
    eventually(async || {
        matches!(
            get(addr, "/api/peer", &next_ca, None, &[]).await,
            Ok(answer) if answer.served == der(&third.cert)
        )
    })
    .await;
}

#[tokio::test]
async fn a_rotated_client_ca_and_crl_apply_to_new_connections() {
    let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
    let files = Files::new(&server_ca, Some(&client_ca));
    put(&files.path("ca.crl"), &client_ca.crl(&[]));
    let parts = bind(
        &files.yaml(&format!(
            "{}\nclient_auth: required\ncrls: [{}]",
            files.client_ca(),
            files.path("ca.crl").display()
        )),
        peer_routes(),
    )
    .await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());
    let client = client_ca.client("orders", None, 21);
    assert!(
        get(addr, "/api/peer", &server_ca, Some(&client), &[])
            .await
            .is_ok()
    );

    put(&files.path("ca.crl"), &client_ca.crl(&[21]));
    eventually(async || {
        get(addr, "/api/peer", &server_ca, Some(&client), &[])
            .await
            .is_err()
    })
    .await;
}

#[tokio::test]
async fn the_management_listener_has_tls_of_its_own() {
    let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
    let files = Files::new(&server_ca, Some(&client_ca));
    let tls = files.yaml(&format!("{}\nclient_auth: required", files.client_ca()));
    let indented: String = tls.lines().map(|line| format!("  {line}\n")).collect();
    let yaml =
        format!("server:\n  management:\n    address: \"127.0.0.1:0\"\n    tls:\n{indented}");
    let parts = server(&yaml, peer_routes()).unwrap().bind().await.unwrap();
    let api = parts.local_addr().unwrap();
    let management = parts.management_addr().unwrap().unwrap();
    tokio::spawn(parts.serve());

    // The API stays plain HTTP.
    let mut stream = TcpStream::connect(api).await.unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream
        .write_all(b"GET /api/peer HTTP/1.0\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(
        response.starts_with("HTTP/1.0 200") && response.ends_with("anonymous"),
        "{response}"
    );

    // The management listener requires a client certificate.
    assert!(
        get(management, "/j/health/ready", &server_ca, None, &[])
            .await
            .is_err()
    );
    let probe = client_ca.client("kubelet", None, 3);
    let ready = get(management, "/j/health/ready", &server_ca, Some(&probe), &[])
        .await
        .unwrap();
    assert_eq!(ready.status, 200);
}

#[tokio::test]
async fn tls_that_does_not_load_stops_the_service_naming_its_section() {
    let ca = Ca::new("server CA");
    let files = Files::new(&ca, None);
    let bind_err = async |yaml: String| match server(&yaml, peer_routes()).unwrap().bind().await {
        Ok(_) => panic!("must not bind"),
        Err(e) => format!("{e:#}"),
    };

    let err = bind_err(format!(
        "server:\n  tls:\n{}",
        files.yaml("client_auth: optional")
    ))
    .await;
    assert!(
        err.contains("`server.tls`") && err.contains("client_ca"),
        "{err}"
    );

    put(&files.path("server.key"), &ca.server().key);
    let err = bind_err(format!("server:\n  tls:\n{}", files.yaml(""))).await;
    assert!(
        err.contains("`server.tls`") && err.contains("does not belong"),
        "{err}"
    );

    let indented: String = files
        .yaml("")
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect();
    let err = bind_err(format!(
        "server:\n  management:\n    address: \"127.0.0.1:0\"\n    tls:\n{indented}"
    ))
    .await;
    assert!(err.contains("`server.management.tls`"), "{err}");

    // An unknown key in the block is refused before anything is read.
    let err = match server(
        &format!("server:\n  tls:\n{}", files.yaml("client-auth: required")),
        peer_routes(),
    ) {
        Ok(_) => panic!("must not load"),
        Err(e) => format!("{e:#}"),
    };
    assert!(err.contains("client-auth"), "{err}");
}

#[tokio::test]
async fn a_client_that_never_finishes_its_handshake_holds_up_no_one() {
    let ca = Ca::new("server CA");
    let files = Files::new(&ca, None);
    let parts = bind(&files.yaml(""), peer_routes()).await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());

    // Connected, and silent: no ClientHello, ever.
    let _silent: Vec<_> = futures::future::join_all((0..8).map(|_| TcpStream::connect(addr)))
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let answer = tokio::time::timeout(
        Duration::from_secs(5),
        get(addr, "/api/peer", &ca, None, &[]),
    )
    .await
    .expect("served beside the silent clients")
    .unwrap();
    assert_eq!(answer.status, 200);
}

#[tokio::test]
async fn a_connection_opened_before_a_rotation_keeps_working_after_it() {
    let ca = Ca::new("server CA");
    let files = Files::new(&ca, None);
    let parts = bind(&files.yaml(""), peer_routes()).await;
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());
    let mut open = keep_alive(addr, &ca).await;
    assert_eq!(again(&mut open, "/api/peer").await, 200);

    let next = ca.server();
    files.serve(&next);
    eventually(async || {
        matches!(
            get(addr, "/api/peer", &ca, None, &[]).await,
            Ok(answer) if answer.served == der(&next.cert)
        )
    })
    .await;
    assert_eq!(
        again(&mut open, "/api/peer").await,
        200,
        "the open connection stays"
    );
}

/// `GET path` again on a connection kept open, its status.
async fn again(
    sender: &mut hyper::client::conn::http1::SendRequest<Empty<Bytes>>,
    path: &str,
) -> u16 {
    sender.ready().await.unwrap();
    sender
        .send_request(request(path))
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[cfg(feature = "security")]
mod authentication {
    use super::*;
    use jenny_rest::Ctx;
    use jenny_rest::security::Authentication;
    use jenny_security::AuthenticationConfig;
    use jenny_security::authentication::certificate::CertificateAuthConfig;

    /// `/api/whoami` answers the principal's id and attributes, or `anonymous`.
    fn whoami() -> Routes {
        whoami_with(
            AuthenticationConfig::default()
                .with_certificates_enabled(CertificateAuthConfig::default()),
        )
    }

    fn whoami_with(authentication: AuthenticationConfig) -> Routes {
        Routes::new("whoami")
            .get("/whoami", |cx: Ctx| async move {
                match cx.principal() {
                    Some(principal) => serde_json::json!({
                        "id": principal.id(),
                        "subject": principal.attribute::<String>("subject").unwrap(),
                        "san_uri": principal.attribute::<Vec<String>>("san_uri").unwrap(),
                        "serial": principal.attribute::<String>("serial").unwrap(),
                        "credential": principal.credential().unwrap().kind().as_str(),
                        "forwarded_by": principal.attribute::<String>("forwarded_by"),
                    })
                    .to_string(),
                    None => "anonymous".to_string(),
                }
            })
            .layer(Authentication::optional(Arc::new(authentication)))
    }

    #[tokio::test]
    async fn optional_authenticates_the_connection_with_a_certificate_by_its_spiffe_id() {
        let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
        let files = Files::new(&server_ca, Some(&client_ca));
        let parts = bind(
            &files.yaml(&format!("{}\nclient_auth: optional", files.client_ca())),
            whoami(),
        )
        .await;
        let addr = parts.local_addr().unwrap();
        tokio::spawn(parts.serve());

        let anonymous = get(addr, "/api/whoami", &server_ca, None, &[])
            .await
            .unwrap();
        assert_eq!(anonymous.body, "anonymous");

        let spiffe = "spiffe://cluster.local/ns/shop/sa/orders";
        let client = client_ca.client("orders", Some(spiffe), 0x2a);
        for alpn in [&b"h2"[..], b"http/1.1"] {
            let answer = get(addr, "/api/whoami", &server_ca, Some(&client), &[alpn])
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_str(&answer.body).unwrap();
            assert_eq!(body["id"], spiffe);
            assert_eq!(body["subject"], "CN=orders");
            assert_eq!(body["san_uri"], serde_json::json!([spiffe]));
            assert_eq!(body["serial"], "2A");
            assert_eq!(body["credential"], "certificate");
        }

        // Without a URI SAN, the common name.
        let plain = client_ca.client("billing", None, 5);
        let answer = get(addr, "/api/whoami", &server_ca, Some(&plain), &[])
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&answer.body).unwrap();
        assert_eq!(body["id"], "billing");
    }

    #[tokio::test]
    async fn certificate_fields_are_identity_attribute_sources() {
        use jenny_security::identity::{IdentityAuthenticator, IdentitySchema};

        let schema: IdentitySchema = serde_json::from_value(serde_json::json!({
            "email": { "type": "string", "from": [{ "certificate": "san_email" }] },
            "emails": { "type": { "set": "string" }, "from": [{ "certificate": "san_email" }] },
            "dn": { "type": "string", "from": [{ "certificate": "subject" }] },
            "valid_until": { "type": "long", "from": [{ "certificate": "not_after" }] },
        }))
        .unwrap();
        let resolving = IdentityAuthenticator::new(
            Arc::new(
                AuthenticationConfig::default()
                    .with_certificates_enabled(CertificateAuthConfig::default()),
            ),
            schema,
        );
        let routes = Routes::new("whoami")
            .get("/whoami", |cx: Ctx| async move {
                let principal = cx.principal().unwrap();
                serde_json::json!({
                    "id": principal.id(),
                    "attributes": principal.attributes(),
                })
                .to_string()
            })
            .layer(Authentication::required(Arc::new(resolving)));

        let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
        let files = Files::new(&server_ca, Some(&client_ca));
        let parts = bind(
            &files.yaml(&format!("{}\nclient_auth: required", files.client_ca())),
            routes,
        )
        .await;
        let addr = parts.local_addr().unwrap();
        tokio::spawn(parts.serve());

        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, "orders");
        params.subject_alt_names = vec![
            SanType::Rfc822Name("ops@shop.example".try_into().unwrap()),
            SanType::Rfc822Name("oncall@shop.example".try_into().unwrap()),
        ];
        let client = client_ca.issue(params);
        let answer = get(addr, "/api/whoami", &server_ca, Some(&client), &[])
            .await
            .unwrap();
        assert_eq!(answer.status, 200, "{}", answer.body);
        let body: serde_json::Value = serde_json::from_str(&answer.body).unwrap();
        assert_eq!(body["id"], "orders");
        let attributes = &body["attributes"];
        // A list field fills a set whole, and a string with its first entry.
        assert_eq!(attributes["email"], "ops@shop.example");
        assert_eq!(
            attributes["emails"],
            serde_json::json!(["ops@shop.example", "oncall@shop.example"])
        );
        assert_eq!(attributes["dn"], "CN=orders");
        assert!(attributes["valid_until"].as_u64().unwrap() > 0);
        // Only the declared attributes: the raw fields are gone.
        assert_eq!(attributes.as_object().unwrap().len(), 4, "{attributes}");
    }

    #[tokio::test]
    async fn a_verified_certificate_that_names_no_one_is_answered_401_not_anonymously() {
        let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
        let files = Files::new(&server_ca, Some(&client_ca));
        let tls = files.yaml(&format!("{}\nclient_auth: optional", files.client_ca()));

        // No CN and no URI SAN: nothing to name the principal by.
        let parts = bind(&tls, whoami()).await;
        let addr = parts.local_addr().unwrap();
        tokio::spawn(parts.serve());
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name = DistinguishedName::new();
        let nameless = client_ca.issue(params);
        let answer = get(addr, "/api/whoami", &server_ca, Some(&nameless), &[])
            .await
            .unwrap();
        assert_eq!(answer.status, 401, "{}", answer.body);

        // An authenticator without certificates enabled refuses them too.
        let parts = bind(&tls, whoami_with(AuthenticationConfig::default())).await;
        let addr = parts.local_addr().unwrap();
        tokio::spawn(parts.serve());
        let client = client_ca.client("orders", None, 1);
        let answer = get(addr, "/api/whoami", &server_ca, Some(&client), &[])
            .await
            .unwrap();
        assert_eq!(answer.status, 401);
        assert!(
            answer
                .body
                .contains("certificate authentication is not enabled"),
            "{}",
            answer.body
        );
        // Without a certificate, still anonymous.
        let anonymous = get(addr, "/api/whoami", &server_ca, None, &[])
            .await
            .unwrap();
        assert_eq!(anonymous.body, "anonymous");
    }

    /// `/api/whoami` behind certificate authentication and Cedar `policies`, with the
    /// HTTP schema the docs ship when `schema` is set.
    fn authorized_whoami(policies: &str, schema: bool) -> Routes {
        use jenny_rest::security::Authorization;
        use jenny_security::CedarAuthorizer;

        let mut authorizer = CedarAuthorizer::new(policies).unwrap();
        if schema {
            let http = std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../docs/data/cedar/http.cedarschema"
            ))
            .unwrap();
            authorizer = authorizer.with_schema(&http).unwrap();
        }
        Routes::new("whoami")
            .get("/whoami", |cx: Ctx| async move {
                cx.principal().unwrap().id().to_string()
            })
            .layer(Authorization::new(Arc::new(authorizer)))
            .layer(Authentication::required(Arc::new(
                AuthenticationConfig::default()
                    .with_certificates_enabled(CertificateAuthConfig::default()),
            )))
    }

    #[tokio::test]
    async fn a_certificate_named_admin_is_not_the_user_admin() {
        let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
        let files = Files::new(&server_ca, Some(&client_ca));
        let admin = client_ca.client("admin", None, 0x41);
        let tls = files.yaml(&format!("{}\nclient_auth: required", files.client_ca()));

        for (policy, schema, expected) in [
            (
                r#"permit (principal == User::"admin", action, resource);"#,
                false,
                403,
            ),
            (
                r#"permit (principal == Certificate::"admin", action, resource);"#,
                false,
                200,
            ),
            (
                r#"permit (principal is Certificate, action, resource);"#,
                false,
                200,
            ),
            // With the schema the docs ship, which declares `Certificate`.
            (
                r#"permit (principal == User::"admin", action, resource);"#,
                true,
                403,
            ),
            (
                r#"permit (principal == Certificate::"admin", action == Action::"GET", resource)
                   when { principal.subject == "CN=admin" && principal.serial == "41" };"#,
                true,
                200,
            ),
        ] {
            let parts = bind(&tls, authorized_whoami(policy, schema)).await;
            let addr = parts.local_addr().unwrap();
            let handle = parts.handle();
            let serving = tokio::spawn(parts.serve());
            let answer = get_with(addr, &server_ca, &admin, &[]).await;
            assert_eq!(answer.status, expected, "{policy}: {}", answer.body);
            if expected == 200 {
                assert_eq!(answer.body, "admin");
            }
            handle.shutdown();
            serving.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn a_certificate_named_admin_has_none_of_the_user_admins_memberships() {
        use jenny_core::domain::scope::{Member, Membership, Scope, ScopeId};
        use jenny_core::memory::Memory;
        use jenny_core::port::{Store, StoreScopes};
        use jenny_rest::security::Authorization;
        use jenny_security::CedarAuthorizer;
        use jenny_security::authorization::ScopeSettings;

        let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
        let files = Files::new(&server_ca, Some(&client_ca));
        let admin = client_ca.client("admin", None, 0x42);
        let tls = files.yaml(&format!("{}\nclient_auth: required", files.client_ca()));

        let ops = ScopeId::new("ops").unwrap();
        for member in [
            // Only the user admin, then the certificate admin too.
            vec![Member::user("admin")],
            vec![Member::user("admin"), Member::certificate("admin")],
        ] {
            let scopes = Arc::new(StoreScopes::new(
                Memory::<Scope>::new(),
                Memory::<Membership>::new(),
            ));
            Store::<Scope>::insert(scopes.as_ref(), Scope::new(ops.clone()))
                .await
                .unwrap();
            for member in &member {
                let mut membership = Membership::new(member.clone());
                membership.join(ops.clone());
                Store::<Membership>::insert(scopes.as_ref(), membership)
                    .await
                    .unwrap();
            }
            let authorizer = CedarAuthorizer::new(
                r#"permit (principal, action, resource) when { principal in Scope::"ops" };"#,
            )
            .unwrap()
            .with_scopes(scopes, ScopeSettings::default())
            .unwrap();
            authorizer.refresh_scopes().await.unwrap();
            let routes = Routes::new("whoami")
                .get("/whoami", |cx: Ctx| async move {
                    cx.principal().unwrap().id().to_string()
                })
                .layer(Authorization::new(Arc::new(authorizer)))
                .layer(Authentication::required(Arc::new(
                    AuthenticationConfig::default()
                        .with_certificates_enabled(CertificateAuthConfig::default()),
                )));

            let parts = bind(&tls, routes).await;
            let addr = parts.local_addr().unwrap();
            let handle = parts.handle();
            let serving = tokio::spawn(parts.serve());
            let answer = get_with(addr, &server_ca, &admin, &[]).await;
            let expected = if member.len() == 1 { 403 } else { 200 };
            assert_eq!(answer.status, expected, "{member:?}: {}", answer.body);
            handle.shutdown();
            serving.await.unwrap().unwrap();
        }
    }

    /// `GET path` over TLS like [`get`], with `headers`.
    async fn get_with(
        addr: SocketAddr,
        trust: &Ca,
        client: &Issued,
        headers: &[(&str, &str)],
    ) -> Answer {
        let tls = connect(addr, trust, Some(client), &[b"http/1.1"])
            .await
            .unwrap();
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .unwrap();
        tokio::spawn(connection);
        let mut request = request("/api/whoami");
        for (name, value) in headers {
            request.headers_mut().insert(
                hyper::header::HeaderName::try_from(*name).unwrap(),
                value.parse().unwrap(),
            );
        }
        let response = sender.send_request(request).await.unwrap();
        let status = response.status().as_u16();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        Answer {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
            alpn: None,
            served: Vec::new(),
        }
    }

    #[tokio::test]
    async fn behind_a_trusted_proxy_on_mtls_the_forwarded_certificate_names_the_caller() {
        let (server_ca, client_ca) = (Ca::new("server CA"), Ca::new("client CA"));
        let files = Files::new(&server_ca, Some(&client_ca));
        let tls = format!(
            "{}  forwarded_client_cert:\n    enabled: true\n    trusted_proxies: [\"127.0.0.1\"]\n",
            files.yaml(&format!("{}\nclient_auth: required", files.client_ca()))
        );
        let parts = bind(&tls, whoami()).await;
        let addr = parts.local_addr().unwrap();
        tokio::spawn(parts.serve());

        // The proxy presents its own certificate to the service, and forwards the
        // caller's, from a CA the service does not know.
        let proxy = client_ca.client("ingress", None, 7);
        let caller = Ca::new("edge CA").client("orders", None, 9);
        let encoded: String = caller
            .cert
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => (b as char).to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect();
        let xfcc = format!("Hash=00;Cert=\"{encoded}\"");
        let answer = get_with(
            addr,
            &server_ca,
            &proxy,
            &[("x-forwarded-client-cert", &xfcc)],
        )
        .await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        let body: serde_json::Value = serde_json::from_str(&answer.body).unwrap();
        assert_eq!(body["id"], "orders");
        assert_eq!(body["forwarded_by"], "127.0.0.1");
        assert_eq!(body["credential"], "certificate");

        // Without the header the proxy's own certificate is not taken for a caller's.
        let answer = get_with(addr, &server_ca, &proxy, &[]).await;
        assert_eq!(answer.body, "anonymous");
    }

    /// Users' certificates (ADR-023 Decisions 6): the handshake trusts a people CA and a
    /// machine CA; `security.certificates.user_issuers` lists the people CA only.
    #[tokio::test]
    async fn a_listed_cas_certificate_is_the_user_and_a_machine_ones_of_the_same_cn_is_not() {
        use jenny_core::domain::scope::Member;
        use jenny_core::domain::{DomainError, Profile};
        use jenny_core::memory::Memory;
        use jenny_core::port::{Store, StoreProfiles};
        use jenny_security::CedarAuthorizer;
        use jenny_security::authentication::certificate::{
            CertificateFields, CertificateUser, CertificateUsers,
        };

        /// People are known by their common name, as the machine certificate of the same
        /// CN is named; `nobody` is no one.
        struct Directory;
        #[async_trait::async_trait]
        impl CertificateUsers for Directory {
            async fn user(
                &self,
                fields: &CertificateFields,
                _: &ClientCertificate,
            ) -> Result<Option<CertificateUser>, DomainError> {
                Ok(fields
                    .common_name
                    .as_deref()
                    .filter(|cn| *cn != "nobody")
                    .map(CertificateUser::new))
            }
        }

        let (server_ca, people, machines) = (
            Ca::new("server CA"),
            Ca::new("People CA"),
            Ca::new("Machine CA"),
        );
        let files = Files::new(&server_ca, None);
        put(
            &files.path("ca.crt"),
            &format!("{}{}", people.pem(), machines.pem()),
        );
        put(&files.path("people.pem"), &people.pem());
        let yaml = format!(
            "server:\n  tls:\n{}security:\n  certificates:\n    principal_id: common_name\n    user_issuers: [{}]\n  identity:\n    attributes:\n      department:\n        type: string\n        from: [{{ profile: department }}]\n      email:\n        type: string\n        from: [{{ certificate: san_email }}]\n      display_name:\n        type: string\n        user_editable: true\n",
            files.yaml(&format!("{}\nclient_auth: required", files.client_ca())),
            files.path("people.pem").display(),
        );

        let routes = Routes::new("whoami").get("/whoami", |cx: Ctx| async move {
            let principal = cx.principal().unwrap();
            serde_json::json!({
                "id": principal.id(),
                "subject": principal.subject(),
                "member": Member::of(principal).to_string(),
                "attributes": principal.attributes(),
            })
            .to_string()
        });
        let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
        std::fs::write(file.path(), &yaml).unwrap();
        let args = ServerArgs {
            address: Some("127.0.0.1:0".into()),
            config_path: Some(file.path().to_string_lossy().into_owned()),
            env_prefix: Some("JENNY_TEST_TLS_NONE".into()),
            ..Default::default()
        };
        let source = ConfigSource::load(&args).unwrap();
        let config = source.server_config(&args).unwrap();
        let mut server = JennyServer::from_config(
            config,
            source,
            jenny_core::Service::new("tls-test", "1.0.0"),
        )
        .unwrap();

        // ada's stored profile.
        let store = Memory::<Profile>::new();
        let mut profile = Profile::new("ada");
        profile.set_attribute("department", "Ops");
        profile.set_claimed("display_name", "Ada");
        Store::insert(&store, profile).await.unwrap();
        server.with_profiles(StoreProfiles::new(store)).unwrap();
        let certificates = server
            .certificates()
            .unwrap()
            .expect("security.certificates is set");
        assert_eq!(certificates.user_issuers(), 1);
        let authenticator = server.identity_authenticator(Arc::new(
            AuthenticationConfig::default()
                .with_certificates_enabled(certificates.with_users(Arc::new(Directory))),
        ));
        server.with_authenticator(authenticator.clone());
        server
            .with_authorizer(Arc::new(
                CedarAuthorizer::new(
                    r#"permit (principal is User, action in [Action::"read-own-profile", Action::"write-own-profile"], resource);"#,
                )
                .unwrap(),
            ))
            .unwrap();
        let server = server
            .register(
                RestAdapter::new("tls-test")
                    .unwrap()
                    .mount(routes.layer(Authentication::required(authenticator)))
                    .unwrap(),
            )
            .unwrap();
        let parts = server.bind().await.unwrap();
        let addr = parts.local_addr().unwrap();
        tokio::spawn(parts.serve());
        let whoami = async |client: &Issued| {
            let answer = get(addr, "/api/whoami", &server_ca, Some(client), &[])
                .await
                .unwrap();
            assert_eq!(answer.status, 200, "{}", answer.body);
            serde_json::from_str::<serde_json::Value>(&answer.body).unwrap()
        };
        let person = |ca: &Ca, cn: &str| {
            let mut params = CertificateParams::default();
            params.distinguished_name = DistinguishedName::new();
            params.distinguished_name.push(DnType::CommonName, cn);
            params.subject_alt_names = vec![SanType::Rfc822Name(
                format!("{cn}@people.example").try_into().unwrap(),
            )];
            ca.issue(params)
        };

        // Ada's certificate is the user ada: membership, profile and certificate
        // sources, subject.
        let ada = person(&people, "ada");
        let body = whoami(&ada).await;
        assert_eq!(body["id"], "ada");
        assert_eq!(body["subject"], "User[ada]");
        assert_eq!(body["member"], "user.ada");
        assert_eq!(body["attributes"]["department"], "Ops");
        assert_eq!(body["attributes"]["email"], "ada@people.example");
        let profile = get(addr, "/j/me/profile", &server_ca, Some(&ada), &[])
            .await
            .unwrap();
        assert_eq!(profile.status, 200, "{}", profile.body);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&profile.body).unwrap(),
            serde_json::json!({ "display_name": "Ada" })
        );

        // A machine CA's certificate with the same CN, and so the same id, is the machine
        // certificate `ada`: its kind alone keeps it apart.
        let machine = person(&machines, "ada");
        let body = whoami(&machine).await;
        assert_eq!(body["id"], "ada");
        assert_eq!(body["subject"], "Certificate[ada]");
        assert_eq!(body["member"], "certificate.ada");
        assert!(body["attributes"].get("department").is_none(), "{body}");
        assert_eq!(body["attributes"]["email"], "ada@people.example");
        let profile = get(addr, "/j/me/profile", &server_ca, Some(&machine), &[])
            .await
            .unwrap();
        assert_eq!(profile.status, 403, "{}", profile.body);

        // A people CA's certificate that names no one is refused, never a machine.
        let nobody = get(
            addr,
            "/api/whoami",
            &server_ca,
            Some(&person(&people, "nobody")),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(nobody.status, 401, "{}", nobody.body);
    }

    #[tokio::test]
    async fn a_user_issuer_file_that_does_not_load_stops_the_service_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let load = |yaml: String| match server(&yaml, peer_routes()) {
            Ok(_) => panic!("must not load"),
            Err(e) => format!("{e:#}"),
        };
        let with = |path: &Path| {
            format!(
                "security:\n  certificates:\n    user_issuers: [{}]\n",
                path.display()
            )
        };

        let missing = dir.path().join("missing.pem");
        let err = load(with(&missing));
        assert!(
            err.contains("security.certificates.user_issuers") && err.contains("missing.pem"),
            "{err}"
        );
        let garbage = dir.path().join("garbage.pem");
        std::fs::write(&garbage, "-----BEGIN CERTIFICATE-----\nnot base64\n").unwrap();
        let err = load(with(&garbage));
        assert!(err.contains("garbage.pem"), "{err}");
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "no PEM here\n").unwrap();
        let err = load(with(&empty));
        assert!(
            err.contains("empty.pem") && err.contains("no certificate"),
            "{err}"
        );

        // Unknown keys are refused.
        let err = load("security:\n  certificates:\n    user_issuer: []\n".to_string());
        assert!(err.contains("user_issuer"), "{err}");

        // Two CAs in one file, and the field for machines.
        let both = dir.path().join("both.pem");
        std::fs::write(
            &both,
            format!("{}{}", Ca::new("one").pem(), Ca::new("two").pem()),
        )
        .unwrap();
        let server = server(
            &format!("{}    principal_id: dns_san\n", with(&both)),
            peer_routes(),
        )
        .unwrap();
        let certificates = server.certificates().unwrap().unwrap();
        assert_eq!(certificates.user_issuers(), 2);
        assert_eq!(
            certificates.principal_id,
            jenny_security::authentication::certificate::PrincipalIdField::DnsSan
        );
        // Without the section, none.
        let plain = super::server("", peer_routes()).unwrap();
        assert!(plain.certificates().unwrap().is_none());
    }
}
