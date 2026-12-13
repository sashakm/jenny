//! jenny-messaging's fuzz targets (ADR-036).
//!
//! One target, the principal an inbound event restores from its `caller-subject` under
//! the `envelope` policy ([`Dispatcher::context`]). It lives here, beside the code it
//! drives, rather than with `EventCaller`'s target in `jenny-core` (ADR-001). The table
//! of every target is ADR-036's.

use std::collections::BTreeMap;

use jenny_core::domain::{DomainError, Principal, PrincipalKind};
use jenny_core::port::{CALLER_ACTOR, CALLER_SUBJECT, EventCaller, RestoredCaller};

use crate::inbound::{Dispatcher, PrincipalPolicy, Received};

/// The tags a subject may carry, by `Principal::subject`'s documentation.
const TAGS: [&str; 3] = ["User", "Certificate", "System"];

/// An event whose `caller-subject` is `subject` (none when empty, as an empty header
/// is), with `actor`, dispatched over a trusted transport under the `envelope` policy:
///
/// - never a panic;
/// - `User[<id>]` (a non-empty id, verbatim) runs as the user `<id>`, and
///   `Certificate[<id>]` as the machine certificate `<id>`, both marked
///   [`RestoredCaller`], with the actor as `act.sub`;
/// - `System[<id>]` and no subject run as the service, never as a system principal
///   restored from the header;
/// - anything else is refused as `Forbidden` before a handler runs;
/// - the context's [`EventCaller`] is the header as received.
pub fn envelope(subject: &str, actor: Option<&str>) {
    let service = Principal::system("my-notes", "events");
    let dispatcher = Dispatcher::new(service.clone(), true)
        .with_policy(PrincipalPolicy::Envelope)
        .expect("a trusted transport allows the envelope policy");
    let mut headers = BTreeMap::from([(CALLER_SUBJECT.to_string(), subject.to_string())]);
    if let Some(actor) = actor {
        headers.insert(CALLER_ACTOR.to_string(), actor.to_string());
    }
    let received = Received {
        headers,
        payload: b"{}".to_vec(),
        attempt: 1,
        subject: "MY-NOTES.my-notes.note.created".to_string(),
    };

    let expected = if subject.is_empty() {
        Some(Expected::Service)
    } else {
        TAGS.iter().find_map(|tag| {
            tagged(subject, tag).map(|id| match *tag {
                "User" => Expected::Restored(PrincipalKind::User, id),
                "Certificate" => Expected::Restored(PrincipalKind::Certificate, id),
                _ => Expected::Service,
            })
        })
    };

    let cx = match (dispatcher.context(&received), expected) {
        (Err(error), None) => {
            assert!(
                matches!(error, DomainError::Forbidden { .. }),
                "`{subject}` refused with {error:?}, not as forbidden"
            );
            return;
        }
        (Err(error), Some(expected)) => panic!("`{subject}` ({expected:?}) refused: {error:?}"),
        (Ok(_), None) => panic!("`{subject}` names no kind, and was not refused"),
        (Ok(cx), Some(expected)) => {
            let principal = cx.principal().expect("a principal").clone();
            match expected {
                Expected::Service => {
                    assert_eq!(principal, service, "`{subject}` did not run as the service");
                    assert!(cx.get::<RestoredCaller>().is_none());
                }
                Expected::Restored(kind, id) => {
                    assert_eq!(principal.kind(), kind, "`{subject}`");
                    assert_eq!(principal.id(), id, "`{subject}`");
                    assert!(cx.get::<RestoredCaller>().is_some());
                    let act = principal
                        .attributes()
                        .get("act")
                        .and_then(|act| act.get("sub"))
                        .and_then(|sub| sub.as_str());
                    assert_eq!(act, actor.filter(|actor| !actor.is_empty()));
                }
            }
            if principal.kind() == PrincipalKind::System {
                assert_eq!(
                    principal, service,
                    "a system principal restored from `{subject}`"
                );
                assert!(cx.get::<RestoredCaller>().is_none());
            }
            cx
        }
    };
    let caller = cx.get::<EventCaller>();
    if subject.is_empty() {
        assert!(caller.is_none());
    } else {
        let caller = caller.expect("the event's caller");
        assert_eq!(caller.subject, subject);
    }
}

#[derive(Debug)]
enum Expected<'s> {
    Service,
    Restored(PrincipalKind, &'s str),
}

/// The id of `subject` when it is `<tag>[<id>]` with a non-empty id, by the grammar:
/// the tag, `[`, at least one character, and a final `]`.
fn tagged<'s>(subject: &'s str, tag: &str) -> Option<&'s str> {
    let open = tag.len();
    let bytes = subject.as_bytes();
    let well_formed = subject.len() > open + 2
        && subject.starts_with(tag)
        && bytes[open] == b'['
        && bytes[subject.len() - 1] == b']';
    well_formed.then(|| &subject[open + 1..subject.len() - 1])
}

#[cfg(test)]
fn config(default: u32) -> proptest::test_runner::Config {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(default);
    proptest::test_runner::Config {
        cases,
        ..proptest::test_runner::Config::default()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Subjects: well-formed ones of every tag around any id (another subject, brackets,
    /// nothing), tags close to the real ones, cut ones, anything.
    fn subject() -> impl Strategy<Value = String> {
        let tag = prop_oneof![
            4 => prop::sample::select(TAGS.to_vec()).prop_map(str::to_string),
            1 => prop::sample::select(vec!["user", "USER", "Users", "Sys", "Cert", "Foo", "", " User"])
                .prop_map(str::to_string),
        ];
        let id = prop_oneof![
            3 => "[a-z0-9/_.-]{0,10}",
            1 => prop::sample::select(vec![
                "System[my-notes/events]", "my-notes/events", "User[x]", "Certificate[y]", "[", "]", "",
            ])
            .prop_map(str::to_string),
            1 => any::<String>(),
        ];
        let (open, close) = (
            prop::sample::select(vec!["[", "[", "[", "(", ""]),
            prop::sample::select(vec!["]", "]", "]", ")", "", "]]", "] "]),
        );
        prop_oneof![
            8 => (tag, open, id, close).prop_map(|(t, o, i, c)| format!("{t}{o}{i}{c}")),
            1 => any::<String>(),
        ]
    }

    proptest! {
        #![proptest_config(config(512))]

        #[test]
        fn an_event_runs_as_its_subjects_kind_or_is_refused(
            subject in subject(),
            actor in prop::option::of("[a-z]{0,6}"),
        ) {
            envelope(&subject, actor.as_deref());
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        for subject in [
            "User[u-7]",
            "User[System[my-notes/events]]",
            "Certificate[ops]",
            "System[my-notes/events]",
            "System[someone-else/tasks]",
            "User[]",
            "u-7",
            "Foo[x]",
            "",
        ] {
            envelope(subject, None);
            envelope(subject, Some("ada"));
        }
    }
}
