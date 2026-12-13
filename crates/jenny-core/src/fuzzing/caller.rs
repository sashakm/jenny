//! Reading an event's `caller-subject` ([`EventCaller`], ADR-033, #127): `User[<id>]`,
//! `System[<id>]` or `Certificate[<id>]`, by its tag alone.

use crate::port::EventCaller;

/// The tags a subject may carry, by `Principal::subject`'s documentation.
pub const TAGS: [&str; 3] = ["User", "Certificate", "System"];

/// `subject` read as an event's caller:
///
/// - never a panic, and at most one of [`user`](EventCaller::user),
///   [`certificate`](EventCaller::certificate) and [`system`](EventCaller::system) is
///   `Some`;
/// - a subject `<Tag>[<id>]` with a known tag and a non-empty id names that kind, with
///   exactly the text inside the outer brackets as its id, whatever it holds (brackets,
///   another tag);
/// - any other subject names no kind at all.
pub fn event_caller(subject: &str, actor: Option<&str>) {
    let caller = EventCaller {
        subject: subject.to_string(),
        actor: actor.map(str::to_string),
    };
    let read = [caller.user(), caller.certificate(), caller.system()];
    assert!(
        read.iter().filter(|id| id.is_some()).count() <= 1,
        "`{subject}` names more than one kind: {read:?}"
    );
    for (tag, id) in TAGS.iter().zip(read) {
        assert_eq!(id, tagged(subject, tag), "`{subject}` as {tag}");
    }
}

/// The id of `subject` when it is `<tag>[<id>]` with a non-empty id, by the grammar:
/// the tag, `[`, at least one character, and a final `]`.
pub fn tagged<'s>(subject: &'s str, tag: &str) -> Option<&'s str> {
    let open = tag.len();
    let bytes = subject.as_bytes();
    let well_formed = subject.len() > open + 2
        && subject.starts_with(tag)
        && bytes[open] == b'['
        && bytes[subject.len() - 1] == b']';
    well_formed.then(|| &subject[open + 1..subject.len() - 1])
}

#[cfg(test)]
pub(crate) mod strategy {
    use proptest::prelude::*;

    use super::TAGS;

    /// Subjects: well-formed ones of every tag around any id (another subject, brackets,
    /// nothing), tags close to the real ones, cut ones, anything.
    pub fn subject() -> impl Strategy<Value = String> {
        let tag = prop_oneof![
            4 => prop::sample::select(TAGS.to_vec()).prop_map(str::to_string),
            1 => prop::sample::select(vec!["user", "USER", "Users", "Sys", "Cert", "Foo", "", " User"])
                .prop_map(str::to_string),
        ];
        let id = prop_oneof![
            3 => "[a-z0-9/_.-]{0,10}",
            1 => prop::sample::select(vec![
                "System[my-notes/tasks]", "User[x]", "Certificate[y]", "[", "]", "][", "a]b[c", "",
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
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(crate::fuzzing::config(1024))]

        #[test]
        fn a_subject_names_at_most_one_kind_by_its_tag(
            subject in strategy::subject(),
            actor in prop::option::of("[a-z]{0,6}"),
        ) {
            event_caller(&subject, actor.as_deref());
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        for subject in [
            "User[u-7]",
            "User[System[my-notes/tasks]]",
            "Certificate[billing-batch]",
            "System[my-notes/tasks]",
            "User[]",
            "User[u-7",
            "u-7",
            "Foo[x]",
            "User[ü]",
            "Üser[x]",
            "",
        ] {
            event_caller(subject, None);
        }
        assert_eq!(tagged("User[x]", "User"), Some("x"));
        assert_eq!(tagged("User[]", "User"), None);
        assert_eq!(tagged("User[]]", "User"), Some("]"));
        assert_eq!(tagged("Userx[a]", "User"), None);
    }
}
