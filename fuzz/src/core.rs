//! Inputs of `jenny-core`'s targets (and `jenny-messaging`'s, which reads the same
//! `caller-subject`).

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;

use arbitrary::{Arbitrary, Result, Unstructured};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, TimeZone, Utc};
use ipnet::IpNet;
use jenny_core::credentials::ForwardedCertificateFormat;
use jenny_core::domain::MemberKind;
use jenny_core::domain::query::{Check, Criteria, Filter, Ordering, Page, Sort};
use jenny_core::fuzzing::codec::{Choice, Color, Everything, Inner};
use jenny_core::fuzzing::credentials::Forwarding;
use serde_json::{Map, Value};

use crate::generate::*;

/// Characters a listing value is made of: the query syntax's own, digits, letters.
const VALUE: &str = "abcXYZ019 .:-_%,*+\"'\\é";

/// A listing value: of one of the allowlist's kinds, or any text.
pub fn criteria_value(u: &mut Unstructured<'_>) -> Result<String> {
    Ok(match weighted(u, &[3, 1, 1])? {
        0 => word(
            u,
            &[
                "x",
                "7",
                "-3",
                "2.5",
                "1e3",
                "NaN",
                "true",
                "false",
                "",
                "%",
                "_",
                "a%b",
                "\\",
                "6f1c1a2e-6e1b-4c55-8a2b-0c1d2e3f4a5b",
                "2026-12-13T10:00:00Z",
                "2026-12-13",
                "' OR 1=1 --",
                "x'); DROP TABLE notes; --",
                "$1",
                "a.name",
                "title = title",
                "id ASC",
                "::text",
            ],
        )?,
        1 => text(u, VALUE, 0, 8)?,
        _ => any_string(u, 16)?,
    })
}

/// A path: one of `allowed`, or another (dotted, with spaces, empty, anything).
pub fn criteria_path(u: &mut Unstructured<'_>, allowed: &[&str]) -> Result<String> {
    Ok(match weighted(u, &[4, 1, 1])? {
        0 => word(u, allowed)?,
        1 => word(
            u,
            &["", ".", "a..b", "a b", "secret", "title.x", "_x", "x9.y_"],
        )?,
        _ => any_string(u, 12)?,
    })
}

/// `Criteria` over paths mostly from `allowed`, built through the type's constructors.
pub fn criteria(u: &mut Unstructured<'_>, allowed: &[&str]) -> Result<Criteria> {
    let page = Page::new(u.arbitrary()?, u.arbitrary()?);
    let mut criteria = Criteria::new().with_page(page);
    for _ in 0..u.int_in_range(0..=2)? {
        let ordering = one_of(u, &[Ordering::Asc, Ordering::Desc])?;
        if let Ok(sort) = Sort::new(criteria_path(u, allowed)?, ordering) {
            criteria = criteria.with_sort(sort);
        }
    }
    for _ in 0..u.int_in_range(0..=3)? {
        let check = one_of(
            u,
            &[
                Check::Eq,
                Check::Begins,
                Check::Ends,
                Check::Contains,
                Check::Gt,
                Check::St,
            ],
        )?;
        if let Ok(filter) = Filter::new(criteria_path(u, allowed)?, check, criteria_value(u)?) {
            criteria = criteria.with_filter(filter);
        }
    }
    Ok(criteria)
}

/// A JSON document the listing targets select from: mostly with the allowlist's paths.
pub fn document(u: &mut Unstructured<'_>, allowed: &[&str]) -> Result<Value> {
    if weighted(u, &[4, 1])? == 1 {
        return json(u, 3, &[], &criteria_value);
    }
    let mut document = Map::new();
    for path in allowed {
        if !u.arbitrary()? {
            continue;
        }
        let value = json(u, 2, &[], &criteria_value)?;
        match path.split_once('.') {
            Some((outer, inner)) => {
                document.insert(outer.to_string(), serde_json::json!({ inner: value }));
            }
            None => {
                document.insert(path.to_string(), value);
            }
        }
    }
    document.insert("extra".into(), json(u, 2, &[], &criteria_value)?);
    Ok(Value::Object(document))
}

/// Parameter pairs, as gRPC hands them over: the listing's own names, and others.
pub fn params(u: &mut Unstructured<'_>) -> Result<Vec<(String, String)>> {
    list(u, 5, |u| {
        let name = match weighted(u, &[4, 1])? {
            0 => word(
                u,
                &[
                    "filter",
                    "sort",
                    "page",
                    "size",
                    "page[number]",
                    "page[size]",
                ],
            )?,
            _ => any_string(u, 8)?,
        };
        let value = match weighted(u, &[2, 2, 1])? {
            0 => format!(
                "{}:{}:{}",
                criteria_path(u, &["title", "a.b", "n"])?,
                word(
                    u,
                    &["eq", "begins", "ends", "contains", "gt", "st", "EQ", ""]
                )?,
                criteria_value(u)?
            ),
            1 => text(u, "0123456789-+ ", 0, 6)?,
            _ => criteria_value(u)?,
        };
        Ok((name, value))
    })
}

/// The documents and criteria of `Queryable`'s targets.
#[derive(Debug)]
pub struct Selection {
    pub documents: Vec<Value>,
    pub criteria: Criteria,
}

impl<'a> Arbitrary<'a> for Selection {
    crate::seeded!(Selection::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let allowed: Vec<&str> = jenny_core::fuzzing::queryable::ALLOWED
            .iter()
            .map(|(path, _)| *path)
            .collect();
        Ok(Self {
            documents: list(u, 12, |u| document(u, &allowed))?,
            criteria: criteria(u, &allowed)?,
        })
    }
}

/// `Queryable`'s documents with a query string.
#[derive(Debug)]
pub struct SelectionQuery {
    pub documents: Vec<Value>,
    pub query: String,
}

impl<'a> Arbitrary<'a> for SelectionQuery {
    crate::seeded!(SelectionQuery::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let allowed: Vec<&str> = jenny_core::fuzzing::queryable::ALLOWED
            .iter()
            .map(|(path, _)| *path)
            .collect();
        Ok(Self {
            documents: list(u, 12, |u| document(u, &allowed))?,
            query: u.arbitrary()?,
        })
    }
}

/// A protobuf message holding every field kind the derive maps, inside the domain
/// `round_trip` documents: finite floats, timestamps within the well-known
/// `Timestamp`'s range, and JSON whose numbers survive `google.protobuf.Value`'s
/// doubles.
#[derive(Debug)]
pub struct Message(pub Everything);

fn inner(u: &mut Unstructured<'_>) -> Result<Inner> {
    Ok(Inner {
        name: u.arbitrary()?,
        sizes: list(u, 3, |u| u.arbitrary())?,
    })
}

fn color(u: &mut Unstructured<'_>) -> Result<Color> {
    one_of(u, &[Color::Red, Color::Green])
}

fn at(u: &mut Unstructured<'_>) -> Result<DateTime<Utc>> {
    let seconds = u.int_in_range(-62_135_596_800i64..=253_402_300_799)?;
    let nanos = u.int_in_range(0u32..=999_999_999)?;
    Ok(Utc
        .timestamp_opt(seconds, nanos)
        .single()
        .expect("within chrono's range"))
}

fn finite(u: &mut Unstructured<'_>) -> Result<f64> {
    let f: f64 = u.arbitrary()?;
    Ok(if f.is_finite() { f } else { 0.0 })
}

/// JSON whose numbers survive `google.protobuf.Value`'s doubles: integers within 2^53,
/// and finite fractions.
fn proto_json(u: &mut Unstructured<'_>) -> Result<Value> {
    Ok(exact(json(u, 3, &[], &|u| u.arbitrary())?))
}

fn exact(value: Value) -> Value {
    match value {
        Value::Number(n) => {
            let f = n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0);
            let f = (f % 1e15 * 4.0).round() / 4.0;
            if f.fract() != 0.0 {
                Value::from(f)
            } else if f < 0.0 {
                Value::from(f as i64)
            } else {
                Value::from(f as u64)
            }
        }
        Value::Array(items) => Value::Array(items.into_iter().map(exact).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, exact(value)))
                .collect(),
        ),
        other => other,
    }
}

impl<'a> Arbitrary<'a> for Message {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let small: f32 = u.arbitrary()?;
        Ok(Self(Everything {
            inner: inner(u)?,
            count: u.arbitrary()?,
            numbers: list(u, 3, |u| u.arbitrary())?,
            counts: list(u, 2, |u| Ok((u.arbitrary()?, u.arbitrary()?)))?
                .into_iter()
                .collect::<BTreeMap<String, i64>>(),
            at: at(u)?,
            color: color(u)?,
            items: list(u, 2, inner)?,
            note: u.arbitrary()?,
            blob: any_bytes(u, 8)?,
            ratio: finite(u)?,
            flag: u.arbitrary()?,
            named: list(u, 2, |u| Ok((u.arbitrary()?, inner(u)?)))?
                .into_iter()
                .collect::<HashMap<String, Inner>>(),
            extra: proto_json(u)?,
            attributes: list(u, 2, |u| Ok((u.arbitrary()?, proto_json(u)?)))?
                .into_iter()
                .collect(),
            choice: if u.arbitrary()? {
                Choice::Picked(inner(u)?)
            } else {
                Choice::Label(u.arbitrary()?)
            },
            id: uuid::Uuid::from_u128(u.arbitrary()?),
            raw: bytes::Bytes::from(any_bytes(u, 8)?),
            big: u.arbitrary()?,
            small: if small.is_finite() { small } else { 0.0 },
            levels: list(u, 3, color)?,
            by_color: list(u, 2, |u| Ok((u.arbitrary()?, color(u)?)))?
                .into_iter()
                .collect(),
            maybe_color: option(u, color)?,
            when: option(u, at)?,
            values: list(u, 2, |u| Ok((u.arbitrary()?, proto_json(u)?)))?
                .into_iter()
                .collect(),
            maybe_inner: option(u, inner)?,
            unsigned: u.arbitrary()?,
            signed: u.arbitrary()?,
        }))
    }
}

/// Header names `lift` reads, in any case, and others.
fn header_name(u: &mut Unstructured<'_>) -> Result<String> {
    Ok(match weighted(u, &[9, 1])? {
        0 => word(
            u,
            &[
                "authorization",
                "Authorization",
                "AUTHORIZATION",
                "x-forwarded-client-cert",
                "X-Forwarded-Client-Cert",
                "ssl-client-cert",
                "SSL-Client-Cert",
                "x-client-cert",
                "cookie",
            ],
        )?,
        _ => text(u, "abcxyzABCXYZ-", 1, 8)?,
    })
}

/// A header value: an `Authorization` in its spellings, an XFCC header, any bytes.
fn header_value(u: &mut Unstructured<'_>) -> Result<Vec<u8>> {
    Ok(match weighted(u, &[4, 2, 1, 1])? {
        0 => format!(
            "{}{}{}{}",
            word(
                u,
                &[
                    "Bearer", "bearer", "BEARER", "ApiKey", "apikey", "Basic", "Digest", ""
                ]
            )?,
            word(u, &["", " ", "  ", "\t"])?,
            text(u, "abcxyzABCXYZ0189._~+/=-", 0, 12)?,
            word(u, &["", " ", "\t"])?,
        )
        .into_bytes(),
        1 => Xfcc::arbitrary(u)?.values.concat(),
        2 => any_bytes(u, 24)?,
        _ => {
            let mut value = b"Bearer ".to_vec();
            value.extend(any_bytes(u, 8)?);
            value
        }
    })
}

fn net(u: &mut Unstructured<'_>) -> Result<IpNet> {
    Ok(word(
        u,
        &[
            "10.0.0.0/8",
            "192.0.2.7/32",
            "2001:db8::/64",
            "::ffff:10.0.0.7/128",
            "0.0.0.0/0",
        ],
    )?
    .parse()
    .expect("a network"))
}

fn peer(u: &mut Unstructured<'_>) -> Result<Option<IpAddr>> {
    if weighted(u, &[1, 4])? == 0 {
        return Ok(None);
    }
    Ok(Some(
        word(
            u,
            &[
                "10.0.0.7",
                "10.255.0.1",
                "192.0.2.7",
                "192.0.2.8",
                "::ffff:10.0.0.7",
                "::ffff:192.0.2.9",
                "2001:db8::1",
                "2001:db8:1::1",
                "127.0.0.1",
            ],
        )?
        .parse()
        .expect("an address"),
    ))
}

fn format(u: &mut Unstructured<'_>) -> Result<ForwardedCertificateFormat> {
    one_of(
        u,
        &[
            ForwardedCertificateFormat::Xfcc,
            ForwardedCertificateFormat::Nginx,
        ],
    )
}

/// A request as `lift_credentials` takes it.
#[derive(Debug)]
pub struct Lift {
    pub headers: Vec<(String, Vec<u8>)>,
    pub peer: Option<IpAddr>,
    pub certificate: Option<Vec<u8>>,
    pub forwarding: Option<Forwarding>,
}

impl<'a> Arbitrary<'a> for Lift {
    crate::seeded!(Lift::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let headers = list(u, 4, |u| Ok((header_name(u)?, header_value(u)?)))?;
        let peer = peer(u)?;
        let certificate = option(u, |u| {
            let mut der = vec![u.arbitrary()?];
            der.extend(any_bytes(u, 39)?);
            Ok(der)
        })?;
        let forwarding = if weighted(u, &[1, 3])? == 0 {
            None
        } else {
            let format = format(u)?;
            let header = if weighted(u, &[3, 1])? == 0 {
                None
            } else {
                Some(word(
                    u,
                    &[
                        "X-Client-Cert",
                        "ssl-client-cert",
                        "X-FORWARDED-CLIENT-CERT",
                    ],
                )?)
            };
            Some(Forwarding {
                format,
                header,
                trusted_proxies: list(u, 2, net)?,
            })
        };
        Ok(Self {
            headers,
            peer,
            certificate,
            forwarding,
        })
    }
}

/// A short DER-ish certificate: any non-empty bytes, which the PEM parser carries
/// without reading them.
fn der(u: &mut Unstructured<'_>) -> Result<Vec<u8>> {
    let mut der = vec![u.arbitrary()?];
    der.extend(any_bytes(u, 39)?);
    Ok(der)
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
/// must be, or newlines and spaces only.
fn url_encode(pem: &str, how: u8) -> String {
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

/// A well-formed XFCC header around a known certificate, and the certificate it must
/// lift (`None` unless its last hop has exactly one `Cert`).
#[derive(Debug)]
pub struct Xfcc {
    pub values: Vec<Vec<u8>>,
    pub expected: Option<Vec<u8>>,
}

impl<'a> Arbitrary<'a> for Xfcc {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let der = der(u)?;
        let earlier = self::der(u)?;
        let line = u.int_in_range(1..=79)?;
        let how: u8 = u.arbitrary()?;
        let quoted: bool = u.arbitrary()?;
        let key = word(u, &["Cert", "cert", "CERT", " Cert "])?;
        let extra = list(u, 2, |u| {
            word(
                u,
                &[
                    "By=spiffe://a/b",
                    "Hash=00ff",
                    "Subject=\"CN=x,O=y;z\"",
                    "URI=spiffe://c",
                    "DNS=d",
                    "Chain=\"a\\\"b\"",
                    "Certificate=x",
                    "Cert_=y",
                    "",
                ],
            )
        })?;
        let hops = u.int_in_range(0..=2)?;
        let certs = u.int_in_range(0..=2)?;
        let split: bool = u.arbitrary()?;

        let cert = url_encode(&pem(&der, line), how);
        let other = url_encode(&pem(&earlier, 64), how);
        let mut last: Vec<String> = extra;
        for _ in 0..certs {
            last.push(pair(&key, &cert, quoted));
        }
        last.reverse();
        let mut elements: Vec<String> = (0..hops)
            .map(|_| format!("By=x;{}", pair("Cert", &other, !quoted)))
            .collect();
        elements.push(last.join(";"));
        let values = if split {
            elements.iter().map(|e| e.as_bytes().to_vec()).collect()
        } else {
            vec![elements.join(",").into_bytes()]
        };
        Ok(Self {
            values,
            expected: (certs == 1).then_some(der),
        })
    }
}

/// A forwarded-certificate header for `forwarded_certificate`: well formed around a
/// known certificate (XFCC or nginx), one of those with a byte changed, or anything.
#[derive(Debug)]
pub struct Forwarded {
    pub format: ForwardedCertificateFormat,
    pub values: Vec<Vec<u8>>,
    /// `Some` when the header was built around a known certificate.
    pub expected: Option<Option<Vec<u8>>>,
}

impl<'a> Arbitrary<'a> for Forwarded {
    crate::seeded!(Forwarded::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let format = format(u)?;
        let (values, expected) = match format {
            ForwardedCertificateFormat::Xfcc => {
                let xfcc = Xfcc::arbitrary(u)?;
                (xfcc.values, xfcc.expected)
            }
            ForwardedCertificateFormat::Nginx => {
                let der = der(u)?;
                let line = u.int_in_range(1..=79)?;
                let encoded = url_encode(&pem(&der, line), u.arbitrary()?);
                let value = if u.arbitrary()? {
                    format!("  {encoded} ")
                } else {
                    encoded
                };
                (vec![value.into_bytes()], Some(der))
            }
        };
        Ok(match weighted(u, &[2, 2, 1])? {
            0 => Self {
                format,
                values,
                expected: Some(expected),
            },
            1 => {
                let mut values = values;
                let value = &mut values[0];
                if !value.is_empty() {
                    let i = u.choose_index(value.len())?;
                    value[i] = u.arbitrary()?;
                }
                Self {
                    format,
                    values,
                    expected: None,
                }
            }
            _ => Self {
                format,
                values: list(u, 2, |u| {
                    Ok(match weighted(u, &[1, 1])? {
                        0 => any_bytes(u, 40)?,
                        _ => text(u, "Cert=\";,\\%0123456789ABCDEF -", 0, 40)?.into_bytes(),
                    })
                })?,
                expected: None,
            },
        })
    }
}

/// A `caller-subject`: well-formed ones of every tag around any id, tags close to the
/// real ones, cut ones, anything.
pub fn subject(u: &mut Unstructured<'_>) -> Result<String> {
    if weighted(u, &[8, 1])? == 1 {
        return u.arbitrary();
    }
    let tag = match weighted(u, &[4, 1])? {
        0 => word(u, &["User", "Certificate", "System"])?,
        _ => word(
            u,
            &["user", "USER", "Users", "Sys", "Cert", "Foo", "", " User"],
        )?,
    };
    let id = match weighted(u, &[3, 1, 1])? {
        0 => text(u, "abcxyz0189/_.-", 0, 10)?,
        1 => word(
            u,
            &[
                "System[my-notes/tasks]",
                "User[x]",
                "Certificate[y]",
                "[",
                "]",
                "][",
                "a]b[c",
                "",
            ],
        )?,
        _ => u.arbitrary()?,
    };
    let open = word(u, &["[", "[", "[", "(", ""])?;
    let close = word(u, &["]", "]", "]", ")", "", "]]", "] "])?;
    Ok(format!("{tag}{open}{id}{close}"))
}

/// A `caller-subject` and `caller-actor`.
#[derive(Debug)]
pub struct Caller {
    pub subject: String,
    pub actor: Option<String>,
}

impl<'a> Arbitrary<'a> for Caller {
    crate::seeded!(Caller::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            subject: subject(u)?,
            actor: option(u, |u| text(u, "abcdefghijklmnopqrstuvwxyz", 0, 6))?,
        })
    }
}

fn member_kind(u: &mut Unstructured<'_>) -> Result<MemberKind> {
    one_of(
        u,
        &[
            MemberKind::User,
            MemberKind::System,
            MemberKind::Certificate,
        ],
    )
}

/// A member's id: plain, with the key's own separators, empty, any Unicode, long.
fn member_id(u: &mut Unstructured<'_>) -> Result<String> {
    Ok(match weighted(u, &[3, 2, 1, 1, 1])? {
        0 => text(u, "abzABZ0189_-", 0, 8)?,
        1 => text(u, "abz09.=/_ -", 0, 8)?,
        2 => word(
            u,
            &[
                "",
                ".",
                "=",
                "user.x",
                "system=00",
                "a/b",
                "my-notes/tasks",
                "x\0y",
                "ü",
                "75736572",
            ],
        )?,
        3 => u.arbitrary()?,
        _ => text(u, "0123456789abcdef", 200, 400)?,
    })
}

/// A member: its kind and id.
#[derive(Debug)]
pub struct Member {
    pub kind: MemberKind,
    pub id: String,
}

impl<'a> Arbitrary<'a> for Member {
    crate::seeded!(Member::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self {
            kind: member_kind(u)?,
            id: member_id(u)?,
        })
    }
}

/// Two members: the second often the first's id under another kind, or in upper case.
#[derive(Debug)]
pub struct Members(pub Member, pub Member);

impl<'a> Arbitrary<'a> for Members {
    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let a = Member::arbitrary(u)?;
        let b = match weighted(u, &[3, 1, 2])? {
            0 => Member::arbitrary(u)?,
            1 => {
                let b = Member::arbitrary(u)?;
                Member {
                    id: b.id.to_uppercase(),
                    ..b
                }
            }
            _ => Member {
                kind: member_kind(u)?,
                id: a.id.clone(),
            },
        };
        Ok(Self(a, b))
    }
}

/// Parameter pairs for `Criteria::from_params`.
#[derive(Debug)]
pub struct Params(pub Vec<(String, String)>);

impl<'a> Arbitrary<'a> for Params {
    crate::seeded!(Params::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        Ok(Self(params(u)?))
    }
}

// The raw forms of the inputs: how a `seed:` input maps onto a target's arguments.

/// Documents the raw forms of `Queryable`'s targets select from, as its tests write
/// them.
fn sample_documents() -> Vec<Value> {
    vec![
        serde_json::json!({ "title": "milk", "priority": 3, "score": 0.5, "done": false,
            "id": "6f1c1a2e-6e1b-4c55-8a2b-0c1d2e3f4a5b", "at": "2026-12-13T10:00:00Z",
            "author": { "name": "ada" } }),
        serde_json::json!({ "title": "Milk and honey", "priority": "3", "done": true }),
        serde_json::json!({ "title": null, "author": "ada", "extra": [1, 2] }),
        serde_json::json!([1, "x"]),
    ]
}

/// The query string a raw form holds.
fn seed_query(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).into_owned()
}

impl Params {
    /// A query string, split into its pairs.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        Ok(Self(
            form_urlencoded::parse(raw)
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect(),
        ))
    }
}

impl Selection {
    /// A query string that parses, over the sample documents.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let criteria = Criteria::from_query(&seed_query(raw))
            .map_err(|_| arbitrary::Error::IncorrectFormat)?;
        Ok(Self {
            documents: sample_documents(),
            criteria,
        })
    }
}

impl SelectionQuery {
    /// A query string, over the sample documents.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        Ok(Self {
            documents: sample_documents(),
            query: seed_query(raw),
        })
    }
}

impl Lift {
    /// Header lines (`Name: value`) from `10.0.0.7`, a trusted XFCC proxy, over a
    /// connection with a certificate of its own.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let headers = raw
            .split(|b| *b == b'\n')
            .filter_map(|line| {
                let at = line.iter().position(|b| *b == b':')?;
                let value = line[at + 1..].strip_prefix(b" ").unwrap_or(&line[at + 1..]);
                Some((
                    String::from_utf8_lossy(&line[..at]).into_owned(),
                    value.to_vec(),
                ))
            })
            .collect();
        Ok(Self {
            headers,
            peer: Some("10.0.0.7".parse().expect("an address")),
            certificate: Some(b"own".to_vec()),
            forwarding: Some(Forwarding {
                format: ForwardedCertificateFormat::Xfcc,
                header: None,
                trusted_proxies: vec!["10.0.0.0/8".parse().expect("a network")],
            }),
        })
    }
}

impl Forwarded {
    /// `xfcc` or `nginx` on the first line, then the header's value.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let (format, value) = first_line(raw);
        let format = match format.as_str() {
            "nginx" => ForwardedCertificateFormat::Nginx,
            _ => ForwardedCertificateFormat::Xfcc,
        };
        Ok(Self {
            format,
            values: vec![value.to_vec()],
            expected: None,
        })
    }
}

impl Caller {
    /// The subject on the first line, the actor (if any) on the second.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let (subject, rest) = first_line(raw);
        Ok(Self {
            subject,
            actor: (!rest.is_empty()).then(|| String::from_utf8_lossy(rest).into_owned()),
        })
    }
}

impl Member {
    /// `user`, `system` or `certificate` on the first line, then the id.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let (kind, id) = first_line(raw);
        let kind = match kind.as_str() {
            "system" => MemberKind::System,
            "certificate" => MemberKind::Certificate,
            _ => MemberKind::User,
        };
        Ok(Self {
            kind,
            id: String::from_utf8_lossy(id).into_owned(),
        })
    }
}
