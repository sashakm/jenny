//! Scope membership keys ([`Member`], ADR-025): `user.<id>`, `system.<id>`,
//! `certificate.<id>`, or `<kind>=<hex>`, the key a [`Membership`](crate::domain::Membership)
//! is stored under.
//!
//! `jenny-core` has no parser for a key: nothing reads one back. The target parses it
//! by the grammar `Member`'s documentation gives, so that display then parse being the
//! identity shows the key is unambiguous, and checks it against the key rules of every
//! store a membership lives in, restated here from their documentation (the stores'
//! own checks are private to their crates, and Postgres's is the database's).

use crate::domain::{Member, MemberKind};

/// The key `kind` and `id` make:
///
/// - never a panic;
/// - parsed by the documented grammar, it is `(kind, id)` again, so two different pairs
///   never share a key;
/// - the `.` form exactly when the id is non-empty ASCII letters, digits, `-` and `_`;
/// - every store accepts it as a key;
/// - through serde (`RawMember`) it comes back as itself, unless its id is empty, which
///   is refused as invalid.
pub fn member_key(kind: MemberKind, id: &str) {
    let Some(member) = member(kind, id) else {
        return;
    };
    let key = member.to_string();
    assert_eq!(
        parse(&key),
        Some((kind, id.to_string())),
        "`{key}` does not read back"
    );
    let plain = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    assert_eq!(
        key.contains('.'),
        plain,
        "`{key}` is not in the form its id calls for"
    );
    assert_store_key(&key);

    let json = serde_json::to_value(&member).expect("a member serialises");
    match serde_json::from_value::<Member>(json) {
        Ok(back) => {
            assert!(!id.is_empty(), "an empty id was loaded");
            assert_eq!(back, member);
        }
        Err(e) => assert!(id.is_empty(), "`{key}` did not load: {e}"),
    }
}

/// Two members: their keys are the same exactly when they are.
pub fn member_keys(a: (MemberKind, &str), b: (MemberKind, &str)) {
    let (Some(ma), Some(mb)) = (member(a.0, a.1), member(b.0, b.1)) else {
        return;
    };
    let (ka, kb) = (ma.to_string(), mb.to_string());
    assert_eq!(ka == kb, a == b, "{a:?} is `{ka}`, {b:?} is `{kb}`");
}

/// The member `kind` and `id` name, through its constructors; `None` for a system
/// member with an empty id, which nothing can build (`Member::system` joins a service
/// and a component with `/`).
fn member(kind: MemberKind, id: &str) -> Option<Member> {
    let member = match kind {
        MemberKind::User => Member::user(id),
        MemberKind::Certificate => Member::certificate(id),
        MemberKind::System => match id.split_once('/') {
            Some((service, component)) => Member::system(service, component),
            // Any id without a `/` loads as a system member, an empty one aside.
            None => {
                serde_json::from_value(serde_json::json!({ "kind": "system", "id": id })).ok()?
            }
        },
    };
    assert_eq!((member.kind(), member.id()), (kind, id));
    Some(member)
}

/// A key read by `Member`'s documented grammar: `<kind>.<plain id>` or `<kind>=<hex of
/// the id's UTF-8>`, lowercase hex, two digits a byte.
pub fn parse(key: &str) -> Option<(MemberKind, String)> {
    let at = key.find(['.', '='])?;
    let kind = match &key[..at] {
        "user" => MemberKind::User,
        "system" => MemberKind::System,
        "certificate" => MemberKind::Certificate,
        _ => return None,
    };
    let rest = &key[at + 1..];
    let id = if key.as_bytes()[at] == b'.' {
        let plain = !rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
        plain.then(|| rest.to_string())?
    } else {
        if !rest.len().is_multiple_of(2)
            || !rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let bytes = (0..rest.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&rest[i..i + 2], 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        String::from_utf8(bytes).ok()?
    };
    Some((kind, id))
}

/// The key rules of the stores a membership is kept in:
///
/// - `Memory`: any string;
/// - `NatsKv`: not empty, no leading or trailing `.`, only ASCII letters, digits and
///   `-/_=.` (NATS's key grammar, which `NatsKv` checks before writing);
/// - the Postgres stores: a `text` primary key, which holds any UTF-8 but NUL.
#[track_caller]
pub fn assert_store_key(key: &str) {
    let nats = !key.is_empty()
        && !key.starts_with('.')
        && !key.ends_with('.')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-/_=.".contains(c));
    assert!(nats, "`{key}` is not a NATS key");
    assert!(!key.contains('\0'), "`{key}` is not a Postgres text value");
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn kind() -> impl Strategy<Value = MemberKind> {
        prop::sample::select(vec![
            MemberKind::User,
            MemberKind::System,
            MemberKind::Certificate,
        ])
    }

    /// Ids: plain ones, ones with the key's own separators, empty, any Unicode, long.
    fn id() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => "[a-zA-Z0-9_-]{0,8}",
            2 => "[a-z0-9.=/_ -]{0,8}",
            1 => prop::sample::select(vec![
                "", ".", "=", "user.x", "system=00", "a/b", "my-notes/tasks", "x\0y", "ü", "75736572",
            ])
            .prop_map(str::to_string),
            1 => any::<String>(),
            1 => "[a-f0-9]{200,400}",
        ]
    }

    proptest! {
        #![proptest_config(crate::fuzzing::config(1024))]

        #[test]
        fn a_member_key_reads_back_and_fits_every_store(kind in kind(), id in id()) {
            member_key(kind, &id);
        }

        #[test]
        fn two_members_never_share_a_key(
            a in (kind(), id()),
            b in prop_oneof![
                3 => (kind(), id()),
                1 => (kind(), id()).prop_map(|(kind, id)| (kind, id.to_uppercase())),
            ],
        ) {
            member_keys((a.0, &a.1), (b.0, &b.1));
            member_keys((a.0, &a.1), (b.0, &a.1));
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        for kind in [
            MemberKind::User,
            MemberKind::System,
            MemberKind::Certificate,
        ] {
            for id in ["ada", "a.b", "", "ü", "my-notes/tasks", "x=y"] {
                member_key(kind, id);
            }
        }
        member_keys((MemberKind::User, "ada"), (MemberKind::Certificate, "ada"));
        member_keys((MemberKind::User, "61"), (MemberKind::User, "a"));
        assert_eq!(parse("user.ada"), Some((MemberKind::User, "ada".into())));
        assert_eq!(parse("user=61"), Some((MemberKind::User, "a".into())));
        assert_eq!(parse("user=6"), None);
        assert_eq!(parse("user=6A"), None);
        assert_eq!(parse("user.a.b"), None);
    }
}
