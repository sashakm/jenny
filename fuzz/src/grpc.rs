//! Inputs of `jenny-grpc`'s targets.

use arbitrary::{Arbitrary, Result, Unstructured};

use crate::generate::*;

/// A body of gRPC frames (a flag, a big-endian `u32` length that is the message's or
/// another, the message), sometimes cut short or followed by noise; a message size
/// limit; and the points the body is split into HTTP frames at.
#[derive(Debug)]
pub struct Frames {
    pub limit: usize,
    pub body: Vec<u8>,
    pub cuts: Vec<usize>,
}

fn frame(u: &mut Unstructured<'_>) -> Result<Vec<u8>> {
    let flag: u8 = u.arbitrary()?;
    let message = any_bytes(u, 47)?;
    let length = match weighted(u, &[6, 1, 1])? {
        0 => message.len() as u32,
        1 => (message.len() as i64 + u.int_in_range(-3i64..=2)?).max(0) as u32,
        _ => u.arbitrary()?,
    };
    let mut frame = vec![flag];
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend(message);
    Ok(frame)
}

impl<'a> Arbitrary<'a> for Frames {
    crate::seeded!(Frames::from_seed);

    fn arbitrary(u: &mut Unstructured<'a>) -> Result<Self> {
        let limit = match weighted(u, &[4, 1])? {
            0 => u.int_in_range(0..=63)?,
            _ => 4 * 1024 * 1024,
        };
        let mut body = list(u, 4, frame)?.concat();
        if u.arbitrary()? && !body.is_empty() {
            let cut = u.choose_index(body.len())?;
            body.truncate(cut);
        } else {
            body.extend(any_bytes(u, 7)?);
        }
        let cuts = list(u, 7, |u| u.int_in_range(0..=255))?;
        Ok(Self { limit, body, cuts })
    }
}

impl Frames {
    /// The limit in decimal on the first line, then the body, in one HTTP frame.
    fn from_seed(raw: &[u8]) -> Result<Self> {
        let (limit, body) = first_line(raw);
        Ok(Self {
            limit: limit.trim().parse().unwrap_or(4 * 1024 * 1024),
            body: body.to_vec(),
            cuts: vec![],
        })
    }
}
