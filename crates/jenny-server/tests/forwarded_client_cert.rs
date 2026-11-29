//! Client certificates forwarded by trusted proxies (ADR-023, 5/5), against a real plain
//! listener on port 0: the test client connects from 127.0.0.1, which is the proxy or
//! not depending on `trusted_proxies`.
#![cfg(feature = "security")]

use std::net::SocketAddr;
use std::sync::Arc;

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use jenny_rest::security::Authentication;
use jenny_rest::{Ctx, RestAdapter, Routes};
use jenny_security::AuthenticationConfig;
use jenny_security::authentication::certificate::CertificateAuthConfig;
use jenny_server::{ConfigSource, JennyServer, ServerArgs};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType, IsCa, KeyPair,
};
use tokio::net::TcpStream;

/// A client certificate named `cn`, as PEM, from a CA of its own: nothing verifies it
/// here, the proxy would have.
fn client_pem(cn: &str) -> String {
    let mut ca = CertificateParams::default();
    ca.distinguished_name = DistinguishedName::new();
    ca.distinguished_name
        .push(DnType::CommonName, "proxy's client CA");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, cn);
    params
        .signed_by(&KeyPair::generate().unwrap(), &ca)
        .unwrap()
        .pem()
}

/// `text` URL-encoded, as Envoy and nginx write a PEM into a header.
fn url_encoded(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `/api/whoami` answers the principal's id and `forwarded_by`, or `anonymous`.
fn whoami() -> Routes {
    let authentication =
        AuthenticationConfig::default().with_certificates_enabled(CertificateAuthConfig::default());
    Routes::new("whoami")
        .get("/whoami", |cx: Ctx| async move {
            match cx.principal() {
                Some(principal) => format!(
                    "{} via {}",
                    principal.id(),
                    principal
                        .attribute::<String>("forwarded_by")
                        .unwrap_or_else(|| "tls".into())
                ),
                None => "anonymous".to_string(),
            }
        })
        .layer(Authentication::optional(Arc::new(authentication)))
}

fn server(yaml: &str) -> anyhow::Result<JennyServer> {
    let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
    std::fs::write(file.path(), yaml).unwrap();
    let args = ServerArgs {
        address: Some("127.0.0.1:0".into()),
        config_path: Some(file.path().to_string_lossy().into_owned()),
        env_prefix: Some("JENNY_TEST_XFCC_NONE".into()),
        ..Default::default()
    };
    let source = ConfigSource::load(&args)?;
    let config = source.server_config(&args)?;
    JennyServer::from_config(
        config,
        source,
        jenny_core::Service::new("xfcc-test", "1.0.0"),
    )?
    .register(RestAdapter::new("xfcc-test")?.mount(whoami())?)
}

/// Serve `yaml` (the `forwarded_client_cert:` block's lines, or none) and return the
/// address.
async fn serve(block: &str) -> SocketAddr {
    let mut yaml = "server:\n  body_limit: 65536\n".to_string();
    if !block.is_empty() {
        yaml.push_str("  forwarded_client_cert:\n");
        for line in block.lines() {
            yaml.push_str(&format!("    {line}\n"));
        }
    }
    let parts = server(&yaml).unwrap().bind().await.unwrap();
    let addr = parts.local_addr().unwrap();
    tokio::spawn(parts.serve());
    addr
}

/// `GET /api/whoami` over plain HTTP with `headers`: the status and the body.
async fn whoami_with(addr: SocketAddr, headers: &[(&str, &str)]) -> (u16, String) {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = hyper::Request::get("/api/whoami").header(hyper::header::HOST, "localhost");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = sender
        .send_request(request.body(Empty::<Bytes>::new()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

const XFCC: &str = "x-forwarded-client-cert";
const NGINX: &str = "ssl-client-cert";

#[tokio::test]
async fn a_trusted_proxy_forwards_xfcc_and_its_last_hop_names_the_caller() {
    let addr = serve("enabled: true\ntrusted_proxies: [\"127.0.0.0/8\"]").await;
    let xfcc = format!(
        "By=spiffe://mesh/ingress;Hash=00;Cert=\"{}\";Subject=\"CN=ignored,O=x\";URI=spiffe://ignored;DNS=ignored",
        url_encoded(&client_pem("orders"))
    );
    assert_eq!(
        whoami_with(addr, &[(XFCC, &xfcc)]).await,
        (200, "orders via 127.0.0.1".to_string())
    );

    // Several hops: the last one is the caller this proxy saw.
    let hops = format!(
        "Cert={},By=spiffe://mesh/sidecar;Cert={}",
        url_encoded(&client_pem("first-hop")),
        url_encoded(&client_pem("billing"))
    );
    assert_eq!(
        whoami_with(addr, &[(XFCC, &hops)]).await,
        (200, "billing via 127.0.0.1".to_string())
    );

    // No header from the proxy: anonymous, behind `optional`.
    assert_eq!(whoami_with(addr, &[]).await, (200, "anonymous".to_string()));
}

#[tokio::test]
async fn a_trusted_proxy_forwards_the_nginx_header_in_a_configured_name() {
    let addr = serve(
        "enabled: true\nformat: nginx\nheader: x-client-cert\ntrusted_proxies: [\"127.0.0.1\", \"::1\"]",
    )
    .await;
    let pem = url_encoded(&client_pem("reports"));
    assert_eq!(
        whoami_with(addr, &[("x-client-cert", &pem)]).await,
        (200, "reports via 127.0.0.1".to_string())
    );
}

#[tokio::test]
async fn the_header_from_an_untrusted_peer_is_refused_whatever_x_forwarded_for_says() {
    let addr = serve("enabled: true\ntrusted_proxies: [\"10.0.0.0/8\"]").await;
    let xfcc = format!("Cert={}", url_encoded(&client_pem("orders")));
    for headers in [
        vec![(XFCC, xfcc.as_str())],
        vec![
            (XFCC, xfcc.as_str()),
            ("x-forwarded-for", "10.0.0.1"),
            ("forwarded", "for=10.0.0.1"),
        ],
    ] {
        let (status, body) = whoami_with(addr, &headers).await;
        assert_eq!(status, 401, "{body}");
        assert!(body.contains("trusted proxy"), "{body}");
    }
    // Without the header the same peer is served.
    assert_eq!(whoami_with(addr, &[]).await, (200, "anonymous".to_string()));
}

#[tokio::test]
async fn while_disabled_either_header_is_refused() {
    let addr = serve("").await;
    let pem = url_encoded(&client_pem("orders"));
    let xfcc = format!("Cert={pem}");
    for (name, value) in [(XFCC, xfcc.as_str()), (NGINX, pem.as_str())] {
        let (status, body) = whoami_with(addr, &[(name, value)]).await;
        assert_eq!(status, 401, "{name}: {body}");
    }
    let addr = serve("enabled: false\ntrusted_proxies: [\"127.0.0.1\"]").await;
    assert_eq!(whoami_with(addr, &[(XFCC, &xfcc)]).await.0, 401);
}

#[tokio::test]
async fn a_malformed_header_from_the_proxy_is_401_not_anonymous() {
    let addr = serve("enabled: true\ntrusted_proxies: [\"127.0.0.1\"]").await;
    for value in [
        "By=spiffe://mesh;Hash=00".to_string(),
        "Cert=not-a-pem".to_string(),
        format!(
            "Cert={}",
            url_encoded("-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----")
        ),
    ] {
        let (status, body) = whoami_with(addr, &[(XFCC, &value)]).await;
        assert_eq!(status, 401, "`{value}`: {body}");
    }
}

#[tokio::test]
async fn enabling_without_trusted_proxies_or_with_a_bad_one_stops_startup() {
    for (block, expected) in [
        ("enabled: true", "needs `trusted_proxies`"),
        (
            "enabled: true\ntrusted_proxies: []",
            "needs `trusted_proxies`",
        ),
        (
            "enabled: true\ntrusted_proxies: [\"10.0.0.0/33\"]",
            "neither an IP address nor a CIDR",
        ),
        (
            "enabled: true\nheader: \"not a header\"\ntrusted_proxies: [\"::1\"]",
            "is not a header name",
        ),
        (
            "enabled: true\nheader: Authorization\ntrusted_proxies: [\"::1\"]",
            "carries something else",
        ),
    ] {
        let yaml = format!(
            "server:\n  forwarded_client_cert:\n{}",
            block
                .lines()
                .map(|line| format!("    {line}\n"))
                .collect::<String>()
        );
        let error = match server(&yaml).unwrap().bind().await {
            Ok(_) => panic!("`{block}` started"),
            Err(error) => format!("{error:#}"),
        };
        assert!(error.contains(expected), "`{block}`: {error}");
    }
    // An unknown key is refused too, so a typo cannot leave the proxies unchecked.
    let yaml =
        "server:\n  forwarded_client_cert:\n    enabled: true\n    trusted_proxy: [\"::1\"]\n";
    let error = match server(yaml) {
        Ok(_) => panic!("an unknown key was accepted"),
        Err(error) => format!("{error:#}"),
    };
    assert!(error.contains("trusted_proxy"), "{error}");
}
