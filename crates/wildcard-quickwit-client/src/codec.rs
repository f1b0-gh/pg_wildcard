// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use crate::wire::{Reply, Request};
use prost::Message;
use prost::bytes::Buf;
use prost::encoding::{WireType, decode_key, decode_varint};
use tonic::Status;
use tonic::codec::{Codec, DecodeBuf, Decoder};
use tonic_prost::ProstCodec;

type Protobuf = ProstCodec<Request, Reply>;

/// Record the whole protobuf message, including optional server fields we do not use.
pub(crate) struct CountedReply(pub usize);
impl Codec for CountedReply {
    type Encode = Request;
    type Decode = (Reply, usize);
    type Encoder = <Protobuf as Codec>::Encoder;
    type Decoder = ReplyDecoder;

    fn encoder(&mut self) -> Self::Encoder {
        Protobuf::default().encoder()
    }
    fn decoder(&mut self) -> Self::Decoder {
        ReplyDecoder(self.0)
    }
}

pub(crate) struct ReplyDecoder(usize);
impl Decoder for ReplyDecoder {
    type Item = (Reply, usize);
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Status> {
        let bytes = src.remaining();
        if bytes > crate::MESSAGE_BYTES {
            return Err(Status::resource_exhausted("oversized Quickwit reply"));
        }
        let body = src.copy_to_bytes(bytes);
        check_reply(&body, self.0)?;
        let reply = Reply::decode(body).map_err(|_| invalid())?;
        Ok(Some((reply, bytes)))
    }
}

fn invalid() -> Status {
    Status::data_loss("invalid Quickwit protobuf field")
}

/// Read one field without allocating. Length-delimited unknown extension fields stay opaque.
/// Quickwit uses no protobuf groups in any of the decoded message types.
fn field<'a>(input: &mut &'a [u8]) -> Result<(u32, Option<&'a [u8]>), Status> {
    let (tag, wire) = decode_key(input).map_err(|_| invalid())?;
    let len = match wire {
        WireType::Varint => {
            decode_varint(input).map_err(|_| invalid())?;
            return Ok((tag, None));
        }
        WireType::LengthDelimited => {
            usize::try_from(decode_varint(input).map_err(|_| invalid())?).map_err(|_| invalid())?
        }
        WireType::ThirtyTwoBit => 4,
        WireType::SixtyFourBit => 8,
        WireType::StartGroup | WireType::EndGroup => return Err(invalid()),
    };
    let (data, rest) = input.split_at_checked(len).ok_or_else(invalid)?;
    *input = rest;
    Ok((tag, (wire == WireType::LengthDelimited).then_some(data)))
}

fn check_hit(mut bytes: &[u8]) -> Result<(), Status> {
    while !bytes.is_empty() {
        let (tag, data) = field(&mut bytes)?;
        match tag {
            // The producer and admitted split inventory use IDs of at most 255 bytes.
            2 if data.is_none_or(|s| s.len() > 255) => return Err(invalid()),
            10 | 11 => {
                let mut sort = data.ok_or_else(invalid)?;
                while !sort.is_empty() {
                    field(&mut sort)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_reply(mut bytes: &[u8], max_hits: usize) -> Result<(), Status> {
    let mut hits = 0;
    while !bytes.is_empty() {
        let (tag, data) = field(&mut bytes)?;
        match tag {
            2 => {
                if hits == max_hits {
                    return Err(Status::resource_exhausted("too many Quickwit hits"));
                }
                hits += 1;
                check_hit(data.ok_or_else(invalid)?)?;
            }
            // A single failed split invalidates the search. Reject before prost creates
            // any failure buffers, including millions of zero-length repeated fields.
            3 => {
                return Err(Status::failed_precondition(
                    "Quickwit reported a failed split",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Hit, Number, SortValue};
    use tonic::Code;

    #[test]
    fn checks_the_requested_hit_count_before_decoding_repeated_messages() {
        let empty_hits = [0x12, 0].repeat(crate::MESSAGE_BYTES / 2);
        assert_eq!(
            check_reply(&empty_hits, 8).unwrap_err().code(),
            Code::ResourceExhausted
        );
        assert_eq!(
            check_reply(&[0x1a, 0], 4096).unwrap_err().code(),
            Code::FailedPrecondition
        );
        assert!(check_reply(&[], 1).is_ok());
    }

    #[test]
    fn accepts_the_wire_schema_and_opaque_unknown_fields() {
        let reply = Reply {
            total: 1,
            hits: vec![Hit {
                split: "s".into(),
                segment: 42,
                document: 2,
                sort: Some(SortValue {
                    value: Some(Number::Signed(i64::MIN)),
                }),
                secondary: None,
            }],
            failures: vec![],
            attempted: 1,
            successful: 1,
        };
        let mut bytes = reply.encode_to_vec();
        // Unknown length-delimited data may contain arbitrary tag-looking bytes.
        bytes.extend([0x42, 3, 0x13, 0x14, 0xff, 0x4d, 0, 0, 0, 0]);
        assert!(check_reply(&bytes, 1).is_ok());
        assert_eq!(Reply::decode(&*bytes).unwrap(), reply);
    }

    #[test]
    fn rejects_invalid_lengths_varints_groups_and_oversized_split_names() {
        for bad in [
            vec![0x4b, 0x4c],
            vec![0x4c],
            vec![0x12, 2, 0x4b, 0x4c],
            vec![0x12, 4, 0x52, 2, 0x4b, 0x4c],
            vec![0x42, 2, 0xff],
            vec![0x49, 0],
            vec![0x80; 11],
            [vec![0x42], vec![0xff; 9], vec![0x02]].concat(),
            [vec![0x12, 0x83, 2, 0x12, 0x80, 2], vec![b's'; 256]].concat(),
        ] {
            assert_eq!(check_reply(&bad, 8).unwrap_err().code(), Code::DataLoss);
        }
    }
}
