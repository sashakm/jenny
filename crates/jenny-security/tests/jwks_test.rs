//! The JWKS cache and JWT verification against a local stand-in for an identity
//! provider, so the tests run offline and the provider can fail or rotate on demand.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jenny_core::domain::Credentials;
use jenny_core::port::outbound::Authenticator;
use jenny_security::AuthenticationConfig;
use jenny_security::authentication::jwk::{JwkError, JwksCache};
use jenny_security::authentication::jwt::{JwtAuthContextConfig, OidcConfig};
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves whatever key set it currently holds, counting requests, or 503 while down.
struct Provider {
    url: String,
    hits: Arc<AtomicUsize>,
    up: Arc<AtomicBool>,
    keys: Arc<Mutex<Value>>,
}

impl Provider {
    async fn start(keys: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/certs", listener.local_addr().unwrap());
        let provider = Self {
            url,
            hits: Arc::default(),
            up: Arc::new(AtomicBool::new(true)),
            keys: Arc::new(Mutex::new(keys)),
        };

        let (hits, up, keys) = (
            provider.hits.clone(),
            provider.up.clone(),
            provider.keys.clone(),
        );
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (hits, up, keys) = (hits.clone(), up.clone(), keys.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = if up.load(Ordering::SeqCst) {
                        ("200 OK", keys.lock().unwrap().to_string())
                    } else {
                        ("503 Service Unavailable", "{}".to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        provider
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn go_down(&self) {
        self.up.store(false, Ordering::SeqCst);
    }

    fn serve(&self, keys: Value) {
        *self.keys.lock().unwrap() = keys;
    }
}

/// An Ed25519 public key under `kid` (RFC 8037's example key), which the key policy
/// accepts.
fn ed25519(kid: &str) -> Value {
    json!({
        "kty": "OKP", "crv": "Ed25519", "kid": kid,
        "x": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
    })
}

fn key_set(kids: &[&str]) -> Value {
    json!({ "keys": kids.iter().map(|kid| ed25519(kid)).collect::<Vec<_>>() })
}

#[tokio::test]
async fn keys_are_fetched_once_and_then_served_from_the_cache() {
    let provider = Provider::start(key_set(&["k1"])).await;
    let cache = JwksCache::new(&provider.url, 3600);

    cache.read_jwk("k1").await.unwrap();
    cache.read_jwk("k1").await.unwrap();
    assert_eq!(provider.hits(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_lookups_share_one_fetch() {
    let provider = Provider::start(key_set(&["k1"])).await;
    let cache = Arc::new(JwksCache::new(&provider.url, 3600));

    let lookups: Vec<_> = (0..20)
        .map(|_| {
            let cache = cache.clone();
            tokio::spawn(async move { cache.read_jwk("k1").await })
        })
        .collect();
    for lookup in lookups {
        lookup.await.unwrap().unwrap();
    }
    assert_eq!(provider.hits(), 1);
}

#[tokio::test]
async fn a_stale_key_set_is_refreshed() {
    let provider = Provider::start(key_set(&["k1"])).await;
    let cache = JwksCache::new(&provider.url, 0);

    cache.read_jwk("k1").await.unwrap();
    cache.read_jwk("k1").await.unwrap();
    assert_eq!(provider.hits(), 2);
}

#[tokio::test]
async fn an_outage_falls_back_to_the_cached_keys_and_backs_off() {
    let provider = Provider::start(key_set(&["k1"])).await;
    let cache = JwksCache::new(&provider.url, 0);
    cache.read_jwk("k1").await.unwrap();

    provider.go_down();
    cache
        .read_jwk("k1")
        .await
        .expect("a stale key must still verify while the provider is down");
    assert_eq!(provider.hits(), 2, "the refresh was attempted");

    cache.read_jwk("k1").await.unwrap();
    assert_eq!(
        provider.hits(),
        2,
        "right after a failure, the next request does not try again"
    );
}

#[tokio::test]
async fn a_rotated_key_is_picked_up() {
    let provider = Provider::start(key_set(&["k1"])).await;
    let cache = JwksCache::new(&provider.url, 3600).with_unknown_key_refetch(Duration::ZERO);
    cache.read_jwk("k1").await.unwrap();

    provider.serve(key_set(&["k1", "k2"]));
    cache.read_jwk("k2").await.unwrap();
    assert_eq!(provider.hits(), 2);
}

#[tokio::test]
async fn forged_key_ids_do_not_each_cost_a_fetch() {
    let provider = Provider::start(key_set(&["k1"])).await;
    let cache = JwksCache::new(&provider.url, 3600);
    cache.read_jwk("k1").await.unwrap();

    for _ in 0..5 {
        assert!(matches!(
            cache.read_jwk("forged").await,
            Err(JwkError::JwksLookupError())
        ));
    }
    assert_eq!(provider.hits(), 1);
}

#[tokio::test]
async fn without_any_keys_a_failing_provider_is_an_error() {
    let provider = Provider::start(key_set(&["k1"])).await;
    provider.go_down();
    let cache = JwksCache::new(&provider.url, 3600);

    assert!(matches!(
        cache.read_jwk("k1").await,
        Err(JwkError::ProviderError(_))
    ));
    assert!(matches!(
        cache.read_jwk("k1").await,
        Err(JwkError::ProviderError(_))
    ));
    assert_eq!(provider.hits(), 1, "the retry waits out the backoff");
}

const ISSUER: &str = "https://id.example.com/";
const AUDIENCE: &str = "notes-api";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A token signed with the private half of `docs/data/jwk_rsa.json`.
fn token(claims: Value) -> String {
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!(
        "../../../docs/data/private_rsa_key.pem"
    ))
    .unwrap();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("rsa01".to_string());
    jsonwebtoken::encode(&header, &claims, &key).unwrap()
}

fn claims() -> Value {
    json!({
        "sub": "alice",
        "iss": ISSUER,
        "aud": AUDIENCE,
        "iat": now(),
        "exp": now() + 300,
        "roles": ["Reader"],
    })
}

async fn rsa_provider() -> Provider {
    let jwk: Value = serde_json::from_str(include_str!("../../../docs/data/jwk_rsa.json")).unwrap();
    Provider::start(json!({ "keys": [jwk] })).await
}

fn verifier(provider: &Provider) -> JwtAuthContextConfig {
    JwtAuthContextConfig::new(
        JwksCache::new(&provider.url, 3600),
        vec![ISSUER.to_string()],
        vec![AUDIENCE.to_string()],
        vec![],
    )
}

#[tokio::test]
async fn a_valid_token_yields_its_principal() {
    let provider = rsa_provider().await;
    let authenticator = AuthenticationConfig::default().with_jwt_enabled(verifier(&provider));

    let principal = authenticator
        .authenticate(&Credentials::JsonWebToken(token(claims())))
        .await
        .unwrap();
    assert_eq!(principal.id(), "alice");
    assert!(principal.has_role("Reader"));
}

#[tokio::test]
async fn tokens_for_another_audience_issuer_or_time_are_rejected() {
    let provider = rsa_provider().await;
    let verifier = verifier(&provider);

    let mut cases = Vec::new();
    for (field, value) in [
        ("aud", json!("someone-else")),
        ("iss", json!("https://evil.example.com/")),
        ("exp", json!(now() - 3600)),
        ("nbf", json!(now() + 3600)),
    ] {
        let mut claims = claims();
        claims[field] = value;
        cases.push((field, claims));
    }
    for (field, claims) in cases {
        assert!(
            verifier.verify_token(&token(claims)).await.is_err(),
            "a token with the wrong `{field}` must be rejected"
        );
    }
}

#[tokio::test]
async fn a_token_whose_nbf_has_arrived_or_is_within_the_leeway_is_accepted() {
    let provider = rsa_provider().await;
    let verifier = verifier(&provider);
    for nbf in [now() - 3600, now(), now() + 30] {
        let mut claims = claims();
        claims["nbf"] = json!(nbf);
        assert!(
            verifier.verify_token(&token(claims)).await.is_ok(),
            "`nbf` {nbf} at {}",
            now()
        );
    }
}

#[tokio::test]
async fn a_token_signed_with_another_algorithm_than_its_key_declares_is_rejected() {
    let provider = rsa_provider().await;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("rsa01".to_string());
    let forged = jsonwebtoken::encode(
        &header,
        &claims(),
        &jsonwebtoken::EncodingKey::from_secret(b"guess").unwrap(),
    )
    .unwrap();

    let err = verifier(&provider).verify_token(&forged).await.unwrap_err();
    assert!(
        err.to_string().contains("`HS256` is not in the key policy"),
        "{err}"
    );

    // An algorithm of the key's own family, but not the one it declares (RS256).
    let rsa = EncodingKey::from_rsa_pem(RSA_2048).unwrap();
    let err = verifier(&provider)
        .verify_token(&signed(&rsa, Algorithm::PS256, "rsa01"))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match the signing key's declared `RS256`"),
        "{err}"
    );
}

#[test]
fn an_oidc_config_must_check_the_audience_unless_told_not_to() {
    let config = |skip: bool, audience: Option<Vec<String>>| -> OidcConfig {
        serde_json::from_value(json!({
            "issuer": [ISSUER],
            "jwks_url": "https://id.example.com/certs",
            "valid_audience": audience,
            "skip_audience_validation": skip,
        }))
        .unwrap()
    };

    assert!(config(false, None).auth_context_config().is_err());
    assert!(config(false, Some(vec![])).auth_context_config().is_err());
    assert!(
        config(false, Some(vec![AUDIENCE.into()]))
            .auth_context_config()
            .is_ok()
    );
    assert!(config(true, None).auth_context_config().is_ok());
}

/// A signing key from `docs/data/test-keys`, and its public half as a JWK under `kid`.
fn signer(pem: &[u8], alg: Algorithm, kid: &str) -> (EncodingKey, Value) {
    let key = match alg {
        Algorithm::EdDSA => EncodingKey::from_ed_pem(pem),
        Algorithm::ES256 | Algorithm::ES384 => EncodingKey::from_ec_pem(pem),
        _ => EncodingKey::from_rsa_pem(pem),
    }
    .unwrap();
    let mut jwk = serde_json::to_value(Jwk::from_encoding_key(&key, alg).unwrap()).unwrap();
    jwk["kid"] = json!(kid);
    // Most providers do not declare `alg`; the policy must hold without it.
    jwk.as_object_mut().unwrap().remove("alg");
    (key, jwk)
}

fn signed(key: &EncodingKey, alg: Algorithm, kid: &str) -> String {
    let mut header = Header::new(alg);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, &claims(), key).unwrap()
}

const ED25519: &[u8] = include_bytes!("../../../docs/data/test-keys/ed25519.pem");
const P256: &[u8] = include_bytes!("../../../docs/data/test-keys/p256.pem");
const P384: &[u8] = include_bytes!("../../../docs/data/test-keys/p384.pem");
const RSA_2048: &[u8] = include_bytes!("../../../docs/data/private_rsa_key.pem");
const RSA_1024: &[u8] = include_bytes!("../../../docs/data/test-keys/rsa1024.pem");

#[tokio::test]
async fn every_accepted_family_verifies_a_token() {
    let mut cases = vec![
        (ED25519, Algorithm::EdDSA),
        (P256, Algorithm::ES256),
        (P384, Algorithm::ES384),
    ];
    for alg in [
        Algorithm::RS256,
        Algorithm::RS384,
        Algorithm::RS512,
        Algorithm::PS256,
        Algorithm::PS384,
        Algorithm::PS512,
    ] {
        cases.push((RSA_2048, alg));
    }
    for (pem, alg) in cases {
        let (key, jwk) = signer(pem, alg, "k");
        let provider = Provider::start(json!({ "keys": [jwk] })).await;
        let verified = verifier(&provider)
            .verify_token(&signed(&key, alg, "k"))
            .await;
        assert!(verified.is_ok(), "{alg:?}: {verified:?}");
    }
}

#[tokio::test]
async fn an_oct_key_in_the_set_is_dropped_and_the_good_one_still_verifies() {
    let (key, good) = signer(RSA_2048, Algorithm::RS256, "good");
    let provider = Provider::start(json!({ "keys": [
        { "kty": "oct", "kid": "shared", "k": "c2VjcmV0" },
        good,
    ]}))
    .await;
    let verifier = verifier(&provider);

    verifier
        .verify_token(&signed(&key, Algorithm::RS256, "good"))
        .await
        .expect("the good key stays usable");

    let forged = signed(
        &EncodingKey::from_secret(b"secret").unwrap(),
        Algorithm::HS256,
        "shared",
    );
    assert!(verifier.verify_token(&forged).await.is_err());
    assert!(matches!(
        verifier
            .lookup_jwk("shared")
            .await
            .unwrap_err()
            .downcast_ref::<JwkError>(),
        Some(JwkError::JwksLookupError())
    ));
}

#[tokio::test]
async fn a_1024_bit_rsa_key_is_dropped() {
    let (key, jwk) = signer(RSA_1024, Algorithm::RS256, "weak");
    let provider = Provider::start(json!({ "keys": [jwk] })).await;
    let err = verifier(&provider)
        .verify_token(&signed(&key, Algorithm::RS256, "weak"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<JwkError>(),
            Some(JwkError::JwksLookupError())
        ),
        "{err}"
    );
}

#[tokio::test]
async fn an_algorithm_must_match_its_key_even_when_the_key_declares_none() {
    let (_, p256) = signer(P256, Algorithm::ES256, "p256");
    let (_, rsa) = signer(RSA_2048, Algorithm::RS256, "rsa");
    let provider = Provider::start(json!({ "keys": [p256, rsa] })).await;
    let verifier = verifier(&provider);

    // ES384 against a P-256 key: signed with a P-384 key, but naming the P-256 one.
    let (p384, _) = signer(P384, Algorithm::ES384, "p384");
    let err = verifier
        .verify_token(&signed(&p384, Algorithm::ES384, "p256"))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("does not match the signing key, a P-256 key"),
        "{err}"
    );

    // HS256 with the public key as the secret: the classic confusion attack.
    let secret = EncodingKey::from_secret(b"the rsa key's public half").unwrap();
    let err = verifier
        .verify_token(&signed(&secret, Algorithm::HS256, "rsa"))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("`HS256` is not in the key policy"),
        "{err}"
    );
}

#[tokio::test]
async fn an_unsigned_token_is_refused() {
    let provider = rsa_provider().await;
    let encode = |value: Value| {
        use std::fmt::Write;
        let bytes = value.to_string().into_bytes();
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..=chunk.len() {
                out.write_char(alphabet[(n >> (18 - 6 * i) & 63) as usize] as char)
                    .unwrap();
            }
        }
        out
    };
    let unsigned = format!(
        "{}.{}.",
        encode(json!({ "alg": "none", "kid": "rsa01" })),
        encode(claims())
    );
    let err = verifier(&provider)
        .verify_token(&unsigned)
        .await
        .unwrap_err();
    // `jsonwebtoken` has no `none`: the header does not even parse, so no key is looked
    // up and no signature check is skipped.
    let kind = err
        .downcast_ref::<jsonwebtoken::errors::Error>()
        .map(|e| e.kind().clone());
    assert!(
        matches!(kind, Some(jsonwebtoken::errors::ErrorKind::Json(ref e)) if e.to_string().contains("none")),
        "{err:?}"
    );
}

#[test]
fn min_rsa_bits_can_be_raised_but_not_below_2048() {
    let config = |bits: Option<u32>| -> OidcConfig {
        serde_json::from_value(json!({
            "issuer": [ISSUER],
            "jwks_url": "https://id.example.com/certs",
            "valid_audience": [AUDIENCE],
            "min_rsa_bits": bits,
        }))
        .unwrap()
    };
    let err = config(Some(1024)).auth_context_config().unwrap_err();
    assert!(err.to_string().contains("min_rsa_bits"), "{err}");
    assert!(config(Some(2047)).auth_context_config().is_err());
    assert!(config(Some(2048)).auth_context_config().is_ok());
    assert!(config(Some(4096)).auth_context_config().is_ok());
    assert!(config(None).auth_context_config().is_ok());
}

#[tokio::test]
async fn a_raised_floor_refuses_a_2048_bit_key() {
    let provider = rsa_provider().await;
    let config: OidcConfig = serde_json::from_value(json!({
        "issuer": [ISSUER],
        "jwks_url": provider.url,
        "valid_audience": [AUDIENCE],
        "min_rsa_bits": 3072,
    }))
    .unwrap();
    let verifier = config.auth_context_config().unwrap();
    assert!(verifier.verify_token(&token(claims())).await.is_err());

    let config = OidcConfig {
        min_rsa_bits: None,
        ..config
    };
    let verifier = config.auth_context_config().unwrap();
    verifier.verify_token(&token(claims())).await.unwrap();
}

#[tokio::test]
async fn a_bare_origin_issuer_matches_with_or_without_its_trailing_slash() {
    // Zitadel and Janssen name themselves by origin alone, without the slash a parsed
    // `Url` adds; a configured issuer with a path stays exact.
    let provider = rsa_provider().await;
    let verifier_for = |issuer: &str| {
        let config: OidcConfig = serde_json::from_value(json!({
            "issuer": [issuer],
            "jwks_url": provider.url,
            "valid_audience": [AUDIENCE],
        }))
        .unwrap();
        config.auth_context_config().unwrap()
    };
    let with_iss = |iss: &str| {
        let mut claims = claims();
        claims["iss"] = json!(iss);
        token(claims)
    };

    for configured in ["http://localhost:8080", "http://localhost:8080/"] {
        let verifier = verifier_for(configured);
        for presented in ["http://localhost:8080", "http://localhost:8080/"] {
            verifier
                .verify_token(&with_iss(presented))
                .await
                .unwrap_or_else(|e| panic!("{presented} against {configured}: {e}"));
        }
        assert!(
            verifier
                .verify_token(&with_iss("http://localhost:8081"))
                .await
                .is_err()
        );
    }

    let realm = verifier_for("http://localhost:8180/realms/notes");
    realm
        .verify_token(&with_iss("http://localhost:8180/realms/notes"))
        .await
        .unwrap();
    assert!(
        realm
            .verify_token(&with_iss("http://localhost:8180/realms/notes/"))
            .await
            .is_err(),
        "an issuer with a path is compared exactly"
    );
}
