//! jenny-grpc's fuzz targets (ADR-036).
//!
//! Each target is a function that takes raw input and asserts its invariants by
//! panicking; the property tests below and `cargo-fuzz`'s libFuzzer targets call the
//! same functions. The table of every target is ADR-036's.

use bytes::Bytes;
use futures::executor::block_on;
use http_body::Frame;
use http_body_util::{BodyExt, StreamBody};
use tonic::{Code, Status};

use crate::codec::Limited;

/// The body wrapper that answers `RESOURCE_EXHAUSTED` before tonic's `OUT_OF_RANGE`
/// (`codec::Limited`), over `body` split into frames at `cuts` (positions in
/// `body`, in any order, out of range ones ignored), with a message size `limit`:
///
/// - a message whose length prefix says more than `limit` is `RESOURCE_EXHAUSTED`,
///   and no byte from the frame that completes that prefix onwards passes, so none of
///   the message reaches the decoder or the handler;
/// - without one, every byte passes unchanged, a partial last frame included: tonic,
///   not the wrapper, refuses a message that is cut short;
/// - how the body is split into frames changes neither.
pub fn length_prefix(limit: usize, body: &[u8], cuts: &[usize]) {
    let chunks = split(body, cuts);
    let (passed, refused) = drive(limit, &chunks);

    match oversized(limit, body) {
        Some(prefix_end) => {
            let status = refused.unwrap_or_else(|| {
                panic!("a prefix over {limit} ending at {prefix_end} passed in {chunks:?}")
            });
            assert_eq!(status.code(), Code::ResourceExhausted, "{status:?}");
            // Everything before the frame that completed the prefix, and nothing more.
            let before: usize = chunks
                .iter()
                .scan(0, |end, chunk| {
                    *end += chunk.len();
                    Some(*end)
                })
                .take_while(|end| *end < prefix_end)
                .last()
                .unwrap_or(0);
            assert_eq!(passed.len(), before, "bytes passed before the refusal");
            assert_eq!(passed, body[..before]);
        }
        None => {
            assert!(
                refused.is_none(),
                "refused {refused:?} under the limit {limit}"
            );
            assert_eq!(passed, body, "the body changed on its way through");
        }
    }
}

/// Where the first message with a length prefix over `limit` has its prefix complete,
/// reading `body` as gRPC frames: a flag byte, a big-endian `u32` length, the message.
pub fn oversized(limit: usize, body: &[u8]) -> Option<usize> {
    let mut at = 0;
    while at + 5 <= body.len() {
        let length =
            u32::from_be_bytes([body[at + 1], body[at + 2], body[at + 3], body[at + 4]]) as usize;
        if length > limit {
            return Some(at + 5);
        }
        at += 5 + length;
    }
    None
}

fn split(body: &[u8], cuts: &[usize]) -> Vec<Bytes> {
    let mut cuts: Vec<usize> = cuts
        .iter()
        .copied()
        .filter(|cut| *cut > 0 && *cut < body.len())
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    let mut chunks = Vec::new();
    let mut start = 0;
    for cut in cuts.into_iter().chain([body.len()]) {
        chunks.push(Bytes::copy_from_slice(&body[start..cut]));
        start = cut;
    }
    chunks
}

/// The bytes `Limited` let through, and its refusal if it refused.
fn drive(limit: usize, chunks: &[Bytes]) -> (Vec<u8>, Option<Status>) {
    let frames = chunks
        .iter()
        .cloned()
        .map(|chunk| Ok::<_, std::convert::Infallible>(Frame::data(chunk)));
    let mut body = Limited::new(StreamBody::new(futures::stream::iter(frames)), limit);
    let mut passed = Vec::new();
    block_on(async {
        while let Some(frame) = body.frame().await {
            match frame {
                Ok(frame) => {
                    let data = frame.into_data().expect("only data frames were sent");
                    passed.extend_from_slice(&data);
                }
                Err(error) => {
                    let status = error
                        .downcast::<Status>()
                        .unwrap_or_else(|other| panic!("a refusal that is no status: {other}"));
                    return (passed, Some(*status));
                }
            }
        }
        (passed, None)
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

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

    /// One frame: a flag, a length that is the message's or another (more, less, far
    /// more), and the message.
    fn frame() -> impl Strategy<Value = Vec<u8>> {
        (
            any::<u8>(),
            prop::collection::vec(any::<u8>(), 0..48),
            prop_oneof![
                6 => Just(0i64),
                1 => -3i64..3,
                1 => any::<u32>().prop_map(i64::from),
            ],
        )
            .prop_map(|(flag, message, skew)| {
                let length = if skew > 3 {
                    skew as u32
                } else {
                    (message.len() as i64 + skew).max(0) as u32
                };
                let mut frame = vec![flag];
                frame.extend_from_slice(&length.to_be_bytes());
                frame.extend(message);
                frame
            })
    }

    /// A body: frames, sometimes cut short or followed by noise.
    fn body() -> impl Strategy<Value = Vec<u8>> {
        (
            prop::collection::vec(frame(), 0..5),
            any::<prop::sample::Index>(),
            any::<bool>(),
            prop::collection::vec(any::<u8>(), 0..8),
        )
            .prop_map(|(frames, cut, truncate, noise)| {
                let mut body = frames.concat();
                if truncate && !body.is_empty() {
                    body.truncate(cut.index(body.len()));
                } else {
                    body.extend(noise);
                }
                body
            })
    }

    proptest! {
        #![proptest_config(config(512))]

        #[test]
        fn a_message_over_the_limit_never_passes_however_it_is_split(
            limit in prop_oneof![0usize..64, Just(4 * 1024 * 1024)],
            body in body(),
            cuts in prop::collection::vec(0usize..256, 0..8),
        ) {
            length_prefix(limit, &body, &cuts);
        }
    }

    #[test]
    fn the_target_holds_for_the_documented_cases() {
        let mut body = vec![0, 0, 0, 0, 4, 1, 2, 3, 4];
        body.extend([0, 0, 0, 0, 5, 1, 2, 3, 4, 5]);
        length_prefix(4, &body, &[]);
        length_prefix(4, &body, &[1, 2, 3, 9, 10, 12]);
        length_prefix(5, &body, &[3]);
        length_prefix(4, &[0, 0xff, 0xff, 0xff, 0xff], &[2]);
        length_prefix(4, &[0, 0, 0], &[]);
    }
}
