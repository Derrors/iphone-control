//! DTX framing for remoteAXService: reading whole messages, writing method invocations and replies.
//!
//! `remoteAXService` sends hundreds of custom-archived accessibility frames per second and relies on raw wire
//! channel IDs plus 64-way coalesced batch writes (`session.rs`), so frames are read directly here without
//! `RemoteServerClient`'s channel-sign routing (where `idevice::dvt::message::Message::from_reader` negates
//! `wire_channel` via `wire_channel.wrapping_neg()` on even `conversation_index`) or redundant
//! `ns_keyed_archive` decoding. Invocations and replies reuse idevice's message types.

use std::sync::LazyLock;

use idevice::dvt::message::{Aux, AuxValue, Message, MessageHeader, PayloadHeader};
use plist::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::archive::{self, Obj};

/// DTX message types (the first byte of the payload header)
pub const MSG_ACK: u8 = 0;
pub const MSG_INVOCATION: u8 = 2;
pub const MSG_RETURN_VALUE: u8 = 3;

/// One whole message, its fragments joined
#[derive(Debug, Clone)]
pub struct Frame {
    pub identifier: u32,
    pub conversation: u32,
    pub channel: i32,
    pub expects_reply: bool,
    pub msg_type: u8,
    /// The auxiliary arguments that are byte strings (archives), in order
    pub aux: Vec<Vec<u8>>,
    /// The payload proper: the selector of an invocation, the return value of a reply (both archived)
    pub data: Vec<u8>,
}

impl Frame {
    /// The selector of an invocation
    pub fn selector(&self) -> Option<String> {
        if self.msg_type != MSG_INVOCATION || self.data.is_empty() {
            return None;
        }
        archive::decode_root_string(&self.data)
    }

    /// The first auxiliary argument, unarchived (for `processDataFromRemoteDevice:` an NSData holding another
    /// archive)
    pub fn first_arg(&self) -> Option<Obj> {
        self.aux.first().and_then(|b| archive::decode(b).ok())
    }
}

/// The largest message accepted, its fragments joined (a big accessibility reply is a few MB)
pub const MAX_MESSAGE_BYTES: usize = 64 << 20;

/// Reads the next whole message
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Frame> {
    read_frame_within(reader, MAX_MESSAGE_BYTES).await
}

/// Fragments one message may come in, at most: the phone's take a handful
const MAX_FRAGMENTS: usize = 4096;

async fn read_frame_within<R: AsyncRead + Unpin>(reader: &mut R, limit: usize) -> std::io::Result<Frame> {
    let mut payload = Vec::new();
    // headers read for this message: ones that carry nothing (a first fragment, an empty one) don't grow `payload`,
    // so the size limit alone never ends a stream of them
    let mut headers = 0usize;
    loop {
        headers += 1;
        if headers > MAX_FRAGMENTS {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "DTX message in too many fragments"));
        }
        let mut h = [0u8; 32];
        reader.read_exact(&mut h).await?;
        let word = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
        if word(0) != 0x1F3D_5B79 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "not a DTX message"));
        }
        let fragment = u16::from_le_bytes([h[8], h[9]]);
        let fragments = u16::from_le_bytes([h[10], h[11]]);
        if fragments == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid DTX frame: fragment_count is 0"));
        }
        if fragment >= fragments {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid DTX frame: fragment_id ({fragment}) >= fragment_count ({fragments})"),
            ));
        }
        // With several fragments the first one is the header alone
        if fragments > 1 && fragment == 0 {
            continue;
        }
        let len = word(12) as usize;
        // the whole message, all its fragments together, not each one: a header can claim anything
        if payload.len().saturating_add(len) > limit {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "DTX message too large"));
        }
        // read as it comes instead of allocating what the header claims up front
        let read = (&mut *reader).take(len as u64).read_to_end(&mut payload).await?;
        if read < len {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "DTX message cut short"));
        }
        // `fragments > 0` and `fragment < fragments` are checked above, so `fragments - 1` cannot underflow.
        if fragment == fragments - 1 {
            return parse(word(16), word(20), word(24) as i32, word(28) == 1, &payload);
        }
    }
}

fn parse(identifier: u32, conversation: u32, channel: i32, expects_reply: bool, p: &[u8]) -> std::io::Result<Frame> {
    if p.len() < 16 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("DTX payload header shorter than 16 bytes ({} bytes)", p.len()),
        ));
    }
    let msg_type = p[0];
    let aux_len = u32::from_le_bytes([p[4], p[5], p[6], p[7]]) as usize;
    let total = u32::from_le_bytes([p[8], p[9], p[10], p[11]]) as usize;
    if total < aux_len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid DTX payload header: total_length ({total}) < aux_length ({aux_len})"),
        ));
    }
    let payload_end = 16usize.checked_add(total).filter(|&end| end <= p.len()).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("DTX payload total_length ({total}) exceeds frame body ({} bytes)", p.len() - 16),
        )
    })?;
    let aux_end = 16 + aux_len;
    let mut aux_out = Vec::new();
    if aux_len > 0
        && let Ok(aux) = Aux::from_bytes(p[16..aux_end].to_vec())
    {
        aux_out = aux
            .values
            .into_iter()
            .filter_map(|v| match v {
                AuxValue::Array(b) => Some(b),
                _ => None,
            })
            .collect();
    }
    Ok(Frame {
        identifier,
        conversation,
        channel,
        expects_reply,
        msg_type,
        aux: aux_out,
        data: p[aux_end..payload_end].to_vec(),
    })
}

/// Pre-encoded NSKeyedArchive payload for the hot-path selector `"processDataFromHost:"`, derived once from
/// `idevice`'s `Message::serialize` so every walk/request invocation avoids re-archiving the same selector string.
static PROCESS_DATA_FROM_HOST_SELECTOR: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let raw = Message::new(
        MessageHeader::new(0, 1, 0, 0, 0, false),
        PayloadHeader::method_invocation(),
        None,
        Some(Value::String("processDataFromHost:".into())),
    )
    .serialize();
    // 32-byte MessageHeader + 16-byte PayloadHeader; aux is empty so the trailing bytes are the archived selector.
    debug_assert!(raw.len() >= 48);
    raw[48..].to_vec()
});

/// A method invocation on the global channel; `args` are archives
pub fn invocation(identifier: u32, selector: &str, args: Vec<Vec<u8>>, expects_reply: bool) -> Vec<u8> {
    let aux = (!args.is_empty()).then(|| Aux::from_values(args.into_iter().map(AuxValue::Array).collect()));
    Message::new(
        MessageHeader::new(0, 1, identifier, 0, 0, expects_reply),
        PayloadHeader::method_invocation(),
        aux,
        Some(Value::String(selector.into())),
    )
    .serialize()
}

/// Appends a fire-and-forget `processDataFromHost:` invocation carrying one archived `NSData` argument directly into
/// `out`, reusing [`PROCESS_DATA_FROM_HOST_SELECTOR`] to avoid per-request selector archiving and temporary frame
/// allocations during pipelined tree walks. Wire output is byte-for-byte identical to
/// `invocation(identifier, "processDataFromHost:", vec![arg.to_vec()], false)`.
pub(crate) fn push_host_data_invocation(out: &mut Vec<u8>, identifier: u32, arg: &[u8]) {
    let selector = PROCESS_DATA_FROM_HOST_SELECTOR.as_slice();
    // Single AuxValue::Array entry: 4B PNULL marker (0x0a) + 4B Array type (0x02) + 4B len + arg bytes.
    let values_len = 12usize.checked_add(arg.len()).expect("DTX aux values length overflow");
    // AuxHeader (16 bytes): buffer_size (496) + 0 + values_len + 0.
    let aux_len = 16usize.checked_add(values_len).expect("DTX aux length overflow");
    let total_len = aux_len.checked_add(selector.len()).expect("DTX payload length overflow");
    let msg_len = 16usize.checked_add(total_len).expect("DTX message length overflow");

    let values_len_u32 = u32::try_from(values_len).expect("DTX aux values length exceeds u32");
    let aux_len_u32 = u32::try_from(aux_len).expect("DTX aux length exceeds u32");
    let total_len_u32 = u32::try_from(total_len).expect("DTX payload length exceeds u32");
    let msg_len_u32 = u32::try_from(msg_len).expect("DTX message length exceeds u32");
    let arg_len_u32 = u32::try_from(arg.len()).expect("DTX aux arg length exceeds u32");

    out.reserve(32 + msg_len);
    // MessageHeader (32 bytes)
    out.extend_from_slice(&0x1F3D_5B79_u32.to_le_bytes());
    out.extend_from_slice(&32_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // fragment_id
    out.extend_from_slice(&1_u16.to_le_bytes()); // fragment_count
    out.extend_from_slice(&msg_len_u32.to_le_bytes());
    out.extend_from_slice(&identifier.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // conversation_index
    out.extend_from_slice(&0_i32.to_le_bytes()); // channel
    out.extend_from_slice(&0_u32.to_le_bytes()); // expects_reply = false
    // PayloadHeader (16 bytes)
    out.extend_from_slice(&[MSG_INVOCATION, 0, 0, 0]);
    out.extend_from_slice(&aux_len_u32.to_le_bytes());
    out.extend_from_slice(&total_len_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // flags
    // AuxHeader (16 bytes) + single AuxValue::Array
    out.extend_from_slice(&496_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&values_len_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0x0a_u32.to_le_bytes());
    out.extend_from_slice(&0x02_u32.to_le_bytes());
    out.extend_from_slice(&arg_len_u32.to_le_bytes());
    out.extend_from_slice(arg);
    // Archived selector payload
    out.extend_from_slice(selector);
}

/// The reply to a message that wants one: an empty acknowledgement, or a return value
pub fn reply(to: &Frame, value: Option<Value>) -> Vec<u8> {
    let payload_header = if value.is_some() { PayloadHeader::return_value() } else { PayloadHeader::new() };
    Message::new(
        MessageHeader::new(0, 1, to.identifier, to.conversation.wrapping_add(1), to.channel, false),
        payload_header,
        None,
        value,
    )
    .serialize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_invocation_reads_back() {
        let args = vec![archive::encode_scalar(Value::Boolean(true))];
        let bytes = invocation(9, "clientNeedsAccessibility:", args, true);
        let f = read_frame(&mut &bytes[..]).await.unwrap();
        assert_eq!((f.identifier, f.conversation, f.expects_reply, f.msg_type), (9, 0, true, MSG_INVOCATION));
        assert_eq!(f.selector().as_deref(), Some("clientNeedsAccessibility:"));
        assert_eq!(f.first_arg(), Some(Obj::Bool(true)));
    }

    #[tokio::test]
    async fn a_reply_carries_return_value_or_ack_type() {
        let req = Frame {
            identifier: 7,
            conversation: 0,
            channel: 2,
            expects_reply: true,
            msg_type: MSG_INVOCATION,
            aux: Vec::new(),
            data: Vec::new(),
        };
        let ack = read_frame(&mut &reply(&req, None)[..]).await.unwrap();
        assert_eq!((ack.identifier, ack.conversation, ack.channel, ack.msg_type), (7, 1, 2, MSG_ACK));
        let val = read_frame(&mut &reply(&req, Some(Value::Boolean(true)))[..]).await.unwrap();
        assert_eq!((val.identifier, val.conversation, val.channel, val.msg_type), (7, 1, 2, MSG_RETURN_VALUE));
    }

    /// A fragment's 32-byte header and its bytes
    fn fragment(index: u16, count: u16, data: &[u8]) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend(0x1F3D_5B79u32.to_le_bytes());
        h.extend(32u32.to_le_bytes());
        h.extend(index.to_le_bytes());
        h.extend(count.to_le_bytes());
        h.extend((data.len() as u32).to_le_bytes());
        h.extend([5u32, 0, 0, 0].iter().flat_map(|w| w.to_le_bytes()));
        h.extend(data);
        h
    }

    /// A 16-byte DTX payload header with explicit `(msg_type, aux_len, total_len)` fields.
    fn payload_header(msg_type: u8, aux_len: u32, total_len: u32) -> [u8; 16] {
        let mut h = [0u8; 16];
        h[0] = msg_type;
        h[4..8].copy_from_slice(&aux_len.to_le_bytes());
        h[8..12].copy_from_slice(&total_len.to_le_bytes());
        h
    }

    #[tokio::test]
    async fn the_whole_message_is_limited_not_each_fragment() {
        // the first of several fragments is the header alone
        let parts = |n: usize| {
            let mut frag1 = payload_header(MSG_RETURN_VALUE, 0, (2 * n - 16) as u32).to_vec();
            frag1.resize(n, 1);
            [fragment(0, 3, &[]), fragment(1, 3, &frag1), fragment(2, 3, &vec![2; n])].concat()
        };
        let ok = read_frame_within(&mut &parts(40)[..], 100).await.unwrap();
        assert_eq!(ok.data.len(), 64);
        let e = read_frame_within(&mut &parts(60)[..], 100).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        // a header claiming more than arrives is an error, not a huge allocation
        let mut cut = fragment(0, 1, &[0; 10]);
        cut[12..16].copy_from_slice(&50u32.to_le_bytes());
        let e = read_frame_within(&mut &cut[..], 100).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// Fragments that carry nothing, without end, are refused instead of read for ever; the last valid fragment
    /// (`u16::MAX - 1` of `u16::MAX`) ends its message without overflowing; a conversation at `u32::MAX` wraps
    #[tokio::test]
    async fn odd_fragment_counts_end_and_counters_dont_overflow() {
        let empty: Vec<u8> =
            (0..MAX_FRAGMENTS + 1).flat_map(|i| fragment((i % 100) as u16 + 1, u16::MAX, &[])).collect();
        let e = read_frame_within(&mut &empty[..], 1 << 20).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("too many fragments"), "{e}");
        let last = fragment(u16::MAX - 1, u16::MAX, &payload_header(MSG_ACK, 0, 0));
        let frame = read_frame_within(&mut &last[..], 100).await.expect("the last valid fragment of u16::MAX ends it");
        assert_eq!(frame.msg_type, MSG_ACK);
        let mut asked = read_frame(&mut &invocation(4, "x", vec![], true)[..]).await.unwrap();
        asked.conversation = u32::MAX;
        let ack = read_frame(&mut &reply(&asked, None)[..]).await.unwrap();
        assert_eq!(ack.conversation, 0, "wraps");
    }

    #[tokio::test]
    async fn rejects_payload_shorter_than_16_byte_header() {
        for len in [0usize, 4, 15] {
            let wire = fragment(0, 1, &vec![0u8; len]);
            let err = read_frame(&mut &wire[..]).await.expect_err("payload < 16 bytes must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "len={len}: {err}");
            assert!(err.to_string().contains("shorter than 16"), "len={len}: {err}");
        }
        // Exact 16-byte empty PayloadHeader (standard DTX ACK) is accepted.
        let exact = fragment(0, 1, &payload_header(MSG_ACK, 0, 0));
        let frame = read_frame(&mut &exact[..]).await.expect("16-byte payload header must succeed");
        assert_eq!(frame.msg_type, MSG_ACK);
        assert!(frame.aux.is_empty() && frame.data.is_empty());
    }

    #[tokio::test]
    async fn rejects_total_length_smaller_than_aux_length() {
        for (aux_len, total_len, body_bytes) in [(8u32, 4u32, 8usize), (1, 0, 4)] {
            let mut body = payload_header(MSG_INVOCATION, aux_len, total_len).to_vec();
            body.resize(16 + body_bytes, 0);
            let wire = fragment(0, 1, &body);
            let err = read_frame(&mut &wire[..]).await.expect_err("total_length < aux_length must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
            assert!(err.to_string().contains("total_length"), "{err}");
        }
    }

    #[tokio::test]
    async fn rejects_total_length_exceeding_frame_body() {
        for (total_len, body_bytes) in [(1u32, 0usize), (64, 8), (u32::MAX, 0)] {
            let mut body = payload_header(MSG_RETURN_VALUE, 0, total_len).to_vec();
            body.resize(16 + body_bytes, 0);
            let wire = fragment(0, 1, &body);
            let err = read_frame(&mut &wire[..]).await.expect_err("total_length exceeding frame body must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "total_len={total_len}: {err}");
            assert!(err.to_string().contains("exceeds frame body"), "total_len={total_len}: {err}");
        }
        // Exact match (`16 + total_length == payload.len()`) succeeds.
        let mut exact = payload_header(MSG_RETURN_VALUE, 0, 4).to_vec();
        exact.extend_from_slice(&[1, 2, 3, 4]);
        let wire = fragment(0, 1, &exact);
        let frame = read_frame(&mut &wire[..]).await.expect("exact total_length must succeed");
        assert_eq!(frame.data, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn accepts_trailing_bytes_past_total_length_and_slices_data_at_boundary() {
        // 1. Raw payload with trailing padding past `16 + total_length` succeeds and drops trailing bytes.
        let mut raw_body = payload_header(MSG_RETURN_VALUE, 0, 4).to_vec();
        raw_body.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        raw_body.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let wire = fragment(0, 1, &raw_body);
        let frame = read_frame(&mut &wire[..]).await.expect("frame with trailing bytes must succeed");
        assert_eq!(frame.msg_type, MSG_RETURN_VALUE);
        assert!(frame.aux.is_empty());
        assert_eq!(frame.data, vec![0x11, 0x22, 0x33, 0x44]);

        // 2. Empty payload (`total_length == 0`) with trailing bytes yields empty `data`.
        let mut padded_ack = payload_header(MSG_ACK, 0, 0).to_vec();
        padded_ack.extend_from_slice(&[0xFF; 8]);
        let wire = fragment(0, 1, &padded_ack);
        let ack = read_frame(&mut &wire[..]).await.expect("padded ACK must succeed");
        assert_eq!(ack.msg_type, MSG_ACK);
        assert!(ack.aux.is_empty());
        assert!(ack.data.is_empty());

        // 3. Full invocation carrying both `aux` and archived selector `data` plus trailing frame padding:
        //    `data` must slice cleanly at `[16 + aux_length .. 16 + total_length]`.
        let arg = archive::encode_scalar(Value::Boolean(true));
        let base_wire = invocation(12, "clientNeedsAccessibility:", vec![arg.clone()], true);
        let base_frame = read_frame(&mut &base_wire[..]).await.unwrap();
        let mut padded_wire = base_wire.clone();
        let trailing = [0xAA, 0xBB, 0xCC, 0xDD];
        padded_wire.extend_from_slice(&trailing);
        let old_msg_len = u32::from_le_bytes(padded_wire[12..16].try_into().unwrap());
        padded_wire[12..16].copy_from_slice(&(old_msg_len + trailing.len() as u32).to_le_bytes());

        let padded_frame = read_frame(&mut &padded_wire[..]).await.expect("padded invocation must succeed");
        assert_eq!(padded_frame.aux, vec![arg]);
        assert_eq!(padded_frame.data, base_frame.data);
        assert_eq!(padded_frame.selector().as_deref(), Some("clientNeedsAccessibility:"));
    }

    #[tokio::test]
    async fn rejects_zero_fragment_count() {
        let hdr = payload_header(MSG_ACK, 0, 0);
        for wire in [fragment(0, 0, &hdr), fragment(3, 0, &hdr), [fragment(0, 3, &[]), fragment(1, 0, &hdr)].concat()] {
            let err = read_frame(&mut &wire[..]).await.expect_err("fragment_count == 0 must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
            assert!(err.to_string().contains("fragment_count is 0"), "{err}");
        }
    }

    #[tokio::test]
    async fn rejects_fragment_id_at_or_above_fragment_count() {
        let hdr = payload_header(MSG_ACK, 0, 0);
        for wire in [
            fragment(1, 1, &hdr),
            fragment(u16::MAX, u16::MAX, &hdr),
            fragment(2, 1, &hdr),
            [fragment(0, 2, &[]), fragment(2, 2, &hdr)].concat(),
        ] {
            let err = read_frame(&mut &wire[..]).await.expect_err("fragment_id >= fragment_count must be rejected");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
            assert!(err.to_string().contains("fragment_id"), "{err}");
        }
    }

    #[tokio::test]
    async fn replies_answer_the_conversation() {
        let asked = read_frame(&mut &invocation(4, "hostAPIVersion", vec![], true)[..]).await.unwrap();
        let ack = read_frame(&mut &reply(&asked, None)[..]).await.unwrap();
        assert_eq!((ack.identifier, ack.conversation, ack.expects_reply, ack.msg_type), (4, 1, false, MSG_ACK));
        let answer = read_frame(&mut &reply(&asked, Some(Value::Integer(7u64.into())))[..]).await.unwrap();
        assert_eq!(answer.msg_type, MSG_RETURN_VALUE);
        assert_eq!(archive::decode(&answer.data).unwrap(), Obj::Int(7));
    }

    #[tokio::test]
    async fn preencoded_process_data_from_host_matches_generic_invocation_byte_for_byte() {
        let cases: &[(u32, Vec<u8>)] = &[
            (0, Vec::new()),
            (1, archive::encode_data(b"hello")),
            (42, archive::encode_data(&vec![0xAB; 4096])),
            (u32::MAX, archive::encode_data(b"max-id")),
        ];
        let mut batched = Vec::new();
        for (id, arg) in cases {
            let expected = invocation(*id, "processDataFromHost:", vec![arg.clone()], false);
            let mut fast = Vec::new();
            push_host_data_invocation(&mut fast, *id, arg);
            assert_eq!(fast, expected, "pre-encoded frame must match generic invocation byte-for-byte for id={id}");
            push_host_data_invocation(&mut batched, *id, arg);
        }
        // Multiple invocations appended directly into one batch buffer decode back in order.
        let mut cursor = &batched[..];
        for (id, arg) in cases {
            let frame = read_frame(&mut cursor).await.unwrap();
            assert_eq!(
                (frame.identifier, frame.conversation, frame.expects_reply, frame.msg_type),
                (*id, 0, false, MSG_INVOCATION)
            );
            assert_eq!(frame.selector().as_deref(), Some("processDataFromHost:"));
            assert_eq!(frame.aux, vec![arg.clone()]);
        }
        assert!(cursor.is_empty());
    }
}
