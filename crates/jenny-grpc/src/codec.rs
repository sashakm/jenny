//! tonic's codec for DTOs: `tonic-prost`'s, with decoding failures answered as
//! `INVALID_ARGUMENT` (the client sent something that is not the message), and the
//! message size limit enforced as `RESOURCE_EXHAUSTED` before a byte of an oversized
//! message is buffered.

use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

use bytes::{Buf, Bytes, BytesMut};
use http_body::{Body as HttpBody, Frame, SizeHint};
use tonic::codec::{BufferSettings, Codec, DecodeBuf, Decoder};
use tonic::{Code, Status};
use tonic_prost::ProstCodec;

/// `tonic_prost::ProstCodec`, whose decode errors (`INTERNAL` there) are
/// `INVALID_ARGUMENT`.
pub(crate) struct DtoCodec<E, D>(ProstCodec<E, D>);

impl<E, D> Default for DtoCodec<E, D> {
    fn default() -> Self {
        Self(ProstCodec::default())
    }
}

impl<E, D> Codec for DtoCodec<E, D>
where
    E: prost::Message + Send + 'static,
    D: prost::Message + Default + Send + 'static,
{
    type Encode = E;
    type Decode = D;
    type Encoder = <ProstCodec<E, D> as Codec>::Encoder;
    type Decoder = DtoDecoder<<ProstCodec<E, D> as Codec>::Decoder>;

    fn encoder(&mut self) -> Self::Encoder {
        self.0.encoder()
    }

    fn decoder(&mut self) -> Self::Decoder {
        DtoDecoder(self.0.decoder())
    }
}

pub(crate) struct DtoDecoder<D>(D);

impl<D: Decoder<Error = Status>> Decoder for DtoDecoder<D> {
    type Item = D::Item;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Status> {
        self.0.decode(src).map_err(|status| {
            if status.code() == Code::Internal {
                Status::invalid_argument(format!(
                    "the request is not the method's message: {}",
                    status.message()
                ))
            } else {
                status
            }
        })
    }

    fn buffer_settings(&self) -> BufferSettings {
        self.0.buffer_settings()
    }
}

/// A request body that refuses a gRPC message longer than `limit` as soon as its
/// length prefix arrives, with `RESOURCE_EXHAUSTED`.
///
/// tonic's own limit answers `OUT_OF_RANGE`, which gRPC reserves for arguments past a
/// valid range; and an attacker's 4 GiB prefix should not be waited for. tonic turns a
/// body error that is a `Status` into that status.
pub(crate) struct Limited<B> {
    inner: B,
    limit: usize,
    /// Bytes of the current message still to pass, once its prefix was read.
    remaining: usize,
    /// A prefix split over frames, while it is incomplete.
    prefix: BytesMut,
    _body: PhantomData<fn() -> B>,
}

impl<B> Limited<B> {
    pub(crate) fn new(inner: B, limit: usize) -> Self {
        Self {
            inner,
            limit,
            remaining: 0,
            prefix: BytesMut::new(),
            _body: PhantomData,
        }
    }

    /// Walk the message prefixes in `data`, failing on one over the limit.
    fn inspect(&mut self, data: &Bytes) -> Result<(), Status> {
        let mut data = data.clone();
        while data.has_remaining() {
            if self.remaining > 0 {
                let step = self.remaining.min(data.remaining());
                data.advance(step);
                self.remaining -= step;
                continue;
            }
            let need = 5 - self.prefix.len();
            let take = need.min(data.remaining());
            self.prefix.extend_from_slice(&data[..take]);
            data.advance(take);
            if self.prefix.len() == 5 {
                let length = u32::from_be_bytes([
                    self.prefix[1],
                    self.prefix[2],
                    self.prefix[3],
                    self.prefix[4],
                ]) as usize;
                self.prefix.clear();
                if length > self.limit {
                    return Err(Status::resource_exhausted(format!(
                        "the message is {length} bytes, more than the limit of {} bytes",
                        self.limit
                    )));
                }
                self.remaining = length;
            }
        }
        Ok(())
    }
}

impl<B> HttpBody for Limited<B>
where
    B: HttpBody<Data = Bytes> + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    type Data = Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref()
                    && let Err(status) = this.inspect(data)
                {
                    return Poll::Ready(Some(Err(Box::new(status))));
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error.into()))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(length: u32) -> Vec<u8> {
        let mut out = vec![0];
        out.extend_from_slice(&length.to_be_bytes());
        out.extend(std::iter::repeat_n(7, length as usize));
        out
    }

    #[test]
    fn messages_within_the_limit_pass_however_they_are_split() {
        let mut limited = Limited::<http_body_util::Empty<Bytes>>::new(Default::default(), 4);
        let mut bytes = frame(4);
        bytes.extend(frame(0));
        bytes.extend(frame(3));
        for chunk in bytes.chunks(2) {
            limited.inspect(&Bytes::copy_from_slice(chunk)).unwrap();
        }
    }

    #[test]
    fn a_prefix_over_the_limit_is_resource_exhausted() {
        let mut limited = Limited::<http_body_util::Empty<Bytes>>::new(Default::default(), 4);
        limited.inspect(&Bytes::from(frame(2))).unwrap();
        let status = limited
            .inspect(&Bytes::from_static(&[0, 0, 0, 0, 5]))
            .unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }
}
