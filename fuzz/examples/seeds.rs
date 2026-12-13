//! Writes the seed corpora under `fuzz/corpus/<target>/` (`just fuzz-seeds`).
//!
//! Each seed is a vector from the targets' tests: query strings from the listing tests,
//! XFCC and nginx headers from `forwarded.rs`'s, bodies, patches and versions from
//! `jenny-rest`'s, protobuf frames like the contract tests', and tokens, signed keys
//! and certificates minted here with keys generated for this run only (never one from
//! a developer's machine, and none of them kept). A target whose input has a raw form
//! takes it after `seed:` (`jenny_fuzz::generate::SEED`); a target over `&str` or
//! `&[u8]` takes the vector as it is. A structured target without a raw form gets a few
//! fixed byte strings, which `arbitrary` reads as inputs: the tests' vectors are in its
//! generators' word lists.
//!
//! Run from the repository's root: `RUSTFLAGS='--cfg fuzzing' cargo +nightly run
//! --manifest-path fuzz/Cargo.toml --example seeds`. Tokens and keys carry the time
//! they were minted, so a rerun rewrites those seeds; the rest come out the same.

use std::fs;
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jenny_security::authentication::signed_key::{MintRequest, SignedKeys};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use prost::Message as _;
use serde_json::json;

const QUERIES: [&str; 14] = [
    "filter=a%27%3B--:eq:x",
    "filter=at:eq:12:30&filter=title:contains:%25",
    "filter=priority:gt:banana",
    "filter=secret:eq:x",
    "filter=title%3Acontains%3Ahello%20world",
    "filter=title:contains:milk&sort=-at",
    "filter=title:eq:%27%20OR%201%3D1%20--&filter=priority:gt:3&sort=id",
    "page=2&page_size=20&sort=-created_at&filter=status:eq:active",
    "page=2&sort=-created_at&filter=title:contains:milk",
    "q=milk&tenant=acme&sort=title",
    "sort=is_done",
    "filter=author.name:begins:a&filter=done:eq:true&sort=score",
    "filter=id:eq:6f1c1a2e-6e1b-4c55-8a2b-0c1d2e3f4a5b&filter=at:gt:2026-12-13T10:00:00Z",
    "page[number]=3&page[size]=1000",
];

/// The fixed inputs of a structured target: zeros, ones, and a counting pattern.
fn fixed() -> Vec<Vec<u8>> {
    vec![
        vec![0; 64],
        vec![0xff; 64],
        (0..=255u8).collect(),
        (0..=255u8).rev().cycle().step_by(7).take(512).collect(),
    ]
}

fn seed(raw: impl AsRef<[u8]>) -> Vec<u8> {
    [jenny_fuzz::generate::SEED, raw.as_ref()].concat()
}

fn write(root: &Path, target: &str, seeds: Vec<Vec<u8>>) {
    let dir = root.join(target);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("a corpus directory");
    for (i, seed) in seeds.iter().enumerate() {
        fs::write(dir.join(format!("seed-{i:02}")), seed).expect("a seed");
    }
}

/// A key generated for this run, as PKCS#8 PEM.
fn key(alg: &'static rcgen::SignatureAlgorithm) -> rcgen::KeyPair {
    rcgen::KeyPair::generate_for(alg).expect("a key")
}

/// A leaf certificate, self-signed by a key of this run, and its PEM.
fn certificate(common_name: &str, uri: Option<&str>) -> (Vec<u8>, String) {
    let mut params =
        rcgen::CertificateParams::new(vec![format!("{common_name}.example")]).expect("names");
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, common_name);
    if let Some(uri) = uri {
        params
            .subject_alt_names
            .push(rcgen::SanType::URI(uri.try_into().expect("an ASCII URI")));
    }
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let certificate = params
        .self_signed(&key(&rcgen::PKCS_ECDSA_P256_SHA256))
        .expect("a certificate");
    (certificate.der().to_vec(), certificate.pem())
}

/// A token signed by a key of this run.
fn token(alg: Algorithm, key: &EncodingKey, typ: &str, claims: serde_json::Value) -> String {
    let mut header = Header::new(alg);
    header.typ = Some(typ.to_string());
    header.kid = Some("seed".into());
    jsonwebtoken::encode(&header, &claims, key).expect("a token")
}

/// A gRPC frame: no compression, the length, the message.
fn frame(message: &[u8]) -> Vec<u8> {
    let mut frame = vec![0];
    frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
    frame.extend_from_slice(message);
    frame
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus");

    // Listing criteria.
    let queries: Vec<Vec<u8>> = QUERIES.iter().map(|q| q.as_bytes().to_vec()).collect();
    let seeded: Vec<Vec<u8>> = QUERIES.iter().map(seed).collect();
    write(&root, "core_criteria_from_query", queries.clone());
    write(&root, "persistence_build_from_query", queries);
    for target in [
        "core_criteria_from_params",
        "core_queryable_select",
        "core_queryable_select_from_query",
        "persistence_build",
    ] {
        write(&root, target, seeded.clone());
    }

    // Protobuf: messages with fields of every kind, alone and length-delimited.
    let note = jenny_rest::fuzzing::Note {
        title: "milk".into(),
        tags: vec!["a".into(), "b".into()],
        priority: 2,
    };
    let everything = jenny_core::fuzzing::codec::Everything {
        count: Some(-7),
        numbers: vec![1, -1, i32::MAX],
        note: Some("n".into()),
        blob: vec![0, 1, 2],
        ratio: 0.25,
        flag: true,
        extra: json!({ "a": [1, "x", null], "b": 2.5 }),
        big: u64::MAX,
        unsigned: 3,
        signed: -3,
        ..Default::default()
    };
    write(
        &root,
        "core_codec_decode",
        vec![
            note.encode_to_vec(),
            everything.encode_to_vec(),
            everything.encode_length_delimited_to_vec(),
            jenny_core::fuzzing::codec::Everything::default().encode_to_vec(),
        ],
    );
    write(
        &root,
        "grpc_length_prefix",
        vec![
            seed([b"16\n".as_slice(), &frame(&note.encode_to_vec())].concat()),
            seed([b"4194304\n".as_slice(), &frame(&everything.encode_to_vec())].concat()),
            seed(
                [
                    b"8\n".as_slice(),
                    &frame(b""),
                    &frame(&note.encode_to_vec()),
                ]
                .concat(),
            ),
            seed([b"0\n".as_slice(), &[0, 0xff, 0xff, 0xff, 0xff]].concat()),
        ],
    );

    // Forwarded certificates and the requests that carry them.
    let (der, pem) = certificate("pat", Some("spiffe://cluster.local/ns/a/sa/b"));
    let (_, other) = certificate("proxy", None);
    let encoded = utf8_percent_encode(&pem, NON_ALPHANUMERIC).to_string();
    let encoded_other = utf8_percent_encode(&other, NON_ALPHANUMERIC).to_string();
    let xfcc = [
        format!(
            "By=spiffe://a;Hash=00;Cert=\"{encoded_other}\",By=spiffe://b;Hash=ab;Subject=\"CN=x,O=y;z\";URI=spiffe://c;DNS=d;Cert={encoded}"
        ),
        format!("Cert={encoded}"),
        format!("By=x;Cert=\"{encoded}\""),
        format!("Cert={encoded};Cert={encoded}"),
        "Cert=not-pem".to_string(),
        "Cert=%FF%FE".to_string(),
        "By=x;Hash=y".to_string(),
    ];
    let mut forwarded: Vec<Vec<u8>> = xfcc.iter().map(|x| seed(format!("xfcc\n{x}"))).collect();
    forwarded.push(seed(format!("nginx\n{encoded}")));
    forwarded.push(seed(format!("nginx\n  {} ", pem.replace('\n', "%0A"))));
    write(&root, "core_credentials_forwarded_certificate", forwarded);
    write(
        &root,
        "core_credentials_lift_credentials",
        vec![
            seed("Authorization: Bearer t"),
            seed("authorization: ApiKey k\nssl-client-cert: x"),
            seed(format!("X-Forwarded-Client-Cert: {}", xfcc[0])),
            seed(format!(
                "Authorization: bearer  t \nx-forwarded-client-cert: {}",
                xfcc[1]
            )),
            seed("Authorization: Bearer a\nAuthorization: Bearer b"),
            seed("cookie: x"),
        ],
    );

    // Callers and members.
    let subjects = [
        "User[ada]",
        "System[my-notes/tasks]",
        "Certificate[m-1]\nada",
        "User[]",
        "User[x]]",
        "user[ada]",
        "System[x",
    ];
    let subjects: Vec<Vec<u8>> = subjects.iter().map(seed).collect();
    write(&root, "core_caller_event_caller", subjects.clone());
    write(&root, "messaging_envelope", subjects);
    write(
        &root,
        "core_member_member_key",
        [
            "user\nada",
            "user\na.b",
            "system\nmy-notes/tasks",
            "certificate\nx=y",
            "user\n",
            "user\nü",
        ]
        .iter()
        .map(seed)
        .collect(),
    );

    // REST bodies, patches and versions.
    write(
        &root,
        "rest_body_body",
        vec![
            seed(format!(
                "application/json\n{}",
                serde_json::to_string(&note).unwrap()
            )),
            seed([b"application/protobuf\n".as_slice(), &note.encode_to_vec()].concat()),
            seed("Application/JSON; charset=utf-8\n{\"title\": 7}"),
            seed("text/plain\nmilk"),
            seed("\n"),
            seed(format!(
                "application/json\n{{\"title\":\"{}\"}}",
                "x".repeat(260)
            )),
        ],
    );
    write(
        &root,
        "rest_patch_patch",
        [
            json!([{ "op": "replace", "path": "/title", "value": "eggs" }]),
            json!([{ "op": "add", "path": "/tags/-", "value": "b" }]),
            json!([{ "op": "remove", "path": "/author" }]),
            json!([{ "op": "replace", "path": "/id", "value": "n-2" }]),
            json!([{ "op": "remove", "path": "/items/0/id" }]),
            json!([{ "op": "test", "path": "/priority", "value": 3 }]),
            json!([{ "op": "move", "path": "/title", "from": "/meta/note" }]),
            json!([{ "op": "replace", "path": "", "value": [] }]),
        ]
        .iter()
        .map(|patch| seed(patch.to_string()))
        .collect(),
    );
    write(
        &root,
        "rest_resumption_changes",
        [
            "\n",
            "\nsince=7",
            "\nsince=%227%22",
            "\nsince=seven",
            "7\nsince=seven",
            "W/\"7\"\n",
            "seven\n",
            "8\nsince=6",
        ]
        .iter()
        .map(seed)
        .collect(),
    );
    write(
        &root,
        "rest_resumption_events",
        ["42", "", "W/\"3\"", "+3"].iter().map(seed).collect(),
    );

    // Tokens and signed keys, from keys of this run.
    let ed = key(&rcgen::PKCS_ED25519);
    let p256 = key(&rcgen::PKCS_ECDSA_P256_SHA256);
    let ed_encoding = EncodingKey::from_ed_pem(ed.serialize_pem().as_bytes()).expect("Ed25519");
    let ec_encoding = EncodingKey::from_ec_pem(p256.serialize_pem().as_bytes()).expect("P-256");
    let keys = SignedKeys::builder("my-notes")
        .key("seed", p256.serialize_pem().as_bytes(), false, None)
        .expect("a P-256 key")
        .build()
        .expect("signed keys");
    let minted = keys
        .mint(&MintRequest::new("ada", Duration::from_secs(600)))
        .expect("a signed key");
    let claims = json!({ "sub": "ada", "iss": "https://idp.example", "exp": 4_102_444_800u64 });
    let none = format!(
        "{}.{}.",
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"none","typ":"jenny-key+jwt"}"#),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string()),
    );
    write(
        &root,
        "security_signed_key_is_signed",
        vec![
            seed(minted.key()),
            seed(token(Algorithm::EdDSA, &ed_encoding, "JWT", claims.clone())),
            seed(token(
                Algorithm::ES256,
                &ec_encoding,
                "jenny-key+jwt",
                claims.clone(),
            )),
            seed(token(
                Algorithm::ES256,
                &ec_encoding,
                "JENNY-KEY+JWT",
                claims,
            )),
            seed(none),
            seed("eyJ0eXAiOiJqZW5ueS1rZXkrand0In0.e30."),
            seed("not.a.token"),
        ],
    );

    // Certificates.
    let (machine, _) = certificate("m-1", Some("spiffe://cluster.local/ns/a/sa/m"));
    let mut cut = der.clone();
    cut.truncate(der.len() / 2);
    write(
        &root,
        "security_certificate_certificate",
        vec![
            seed(&der),
            seed(&machine),
            seed(cut),
            seed(BASE64.encode(&der)),
        ],
    );

    // Claim paths.
    write(
        &root,
        "security_identity_claim_path",
        [
            "email",
            "realm_access.roles",
            "a.b.lat",
            "a..b",
            " email",
            "é.x",
            "",
        ]
        .iter()
        .map(seed)
        .collect(),
    );

    // Structured targets without a raw form.
    for target in [
        "core_codec_round_trip",
        "core_member_member_keys",
        "security_cedar_authorize",
        "security_cedar_scoped",
        "security_identity_conform",
        "security_identity_resolve",
        "security_jwt_signed_key_as_token",
        "security_jwt_verify_token",
        "security_signed_key_signed_key",
    ] {
        write(&root, target, fixed());
    }
}
