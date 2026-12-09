mod protos;

use bytes::{BufMut, Bytes, BytesMut};
pub use protos::*;
use quick_protobuf::Writer;

pub const MESSAGE_TYPE_NORMAL: u32 = 0;
pub const MESSAGE_TYPE_PINNED: u32 = 1 << 0;
pub const MESSAGE_TYPE_HIDDEN: u32 = 1 << 1;
pub const MESSAGE_TYPE_HISTORY_KEYS: u32 = 1 << 2;

/// An agent card in a workflow channel (group channel type 3): an ordinary message whose text
/// ends in a fenced `gopala-agent` JSON block. Readers trust it only when its MLS-authenticated
/// sender is the agent it names.
pub const MESSAGE_TYPE_AGENT_CARD: u32 = 1 << 3;

/// `UserMessage.settings` bits understood by the server.
/// The message targets the sender's own devices.
pub const USER_MESSAGE_SETTINGS_SELF_DEVICE: u32 = 1 << 0;
/// An automatic protocol message (session accept, hidden sync): delivering it must not count as
/// the sender accepting the recipient's message request.
pub const USER_MESSAGE_SETTINGS_PROTOCOL: u32 = 1 << 1;

/// The hash a sender puts in `UserMessage.hashValue` and `GroupMessage.hashValue`: XXH3-64 of
/// the plaintext it encrypts (the serialized inner message). Recipients compare it with what
/// they decrypted, and the server with what a reporter sends.
pub fn message_hash(plaintext: &[u8]) -> u64 {
    twox_hash::XxHash3_64::oneshot(plaintext)
}

/// `MessageReport.kind`.
pub const MESSAGE_REPORT_KIND_DIRECT: u32 = 0;
pub const MESSAGE_REPORT_KIND_GROUP: u32 = 1;

/// `MessageReport.reason`.
pub const MESSAGE_REPORT_REASON_OTHER: u32 = 0;
pub const MESSAGE_REPORT_REASON_SPAM: u32 = 1;
pub const MESSAGE_REPORT_REASON_HARASSMENT: u32 = 2;
pub const MESSAGE_REPORT_REASON_HATE: u32 = 3;
pub const MESSAGE_REPORT_REASON_VIOLENCE: u32 = 4;
pub const MESSAGE_REPORT_REASON_SEXUAL: u32 = 5;
pub const MESSAGE_REPORT_REASON_CHILD_SAFETY: u32 = 6;
pub const MESSAGE_REPORT_REASON_SCAM: u32 = 7;
pub const MESSAGE_REPORT_REASON_SELF_HARM: u32 = 8;
pub const MESSAGE_REPORT_REASON_MAX: u32 = MESSAGE_REPORT_REASON_SELF_HARM;

/// `MessageReportAccepted.proof` and friends: what the server's check of a reported message found.
/// The server no longer has the message, or the sender's client sent no hash.
pub const MESSAGE_REPORT_PROOF_NONE: u32 = 0;
/// The reported bytes hash to what the sender uploaded: the sender sent exactly this.
pub const MESSAGE_REPORT_PROOF_VERIFIED: u32 = 1;
/// The reported bytes don't match: the reporter changed the message.
pub const MESSAGE_REPORT_PROOF_MISMATCH: u32 = 2;

/// `MessageReportRecord.status`.
pub const MESSAGE_REPORT_STATUS_PENDING: u32 = 0;
pub const MESSAGE_REPORT_STATUS_ACTIONED: u32 = 1;
pub const MESSAGE_REPORT_STATUS_DISMISSED: u32 = 2;

/// Limits the server enforces on `MessageReport`.
pub const MESSAGE_REPORT_MAX_CONTEXT: usize = 10;
pub const MESSAGE_REPORT_MAX_CONTENT_BYTES: usize = 64 * 1024;
pub const MESSAGE_REPORT_MAX_COMMENT_CHARS: usize = 1000;

pub fn deserialize_proto<'a, 'b: 'a, T: quick_protobuf::MessageRead<'a> + Sized>(
    bytes: &'b [u8],
) -> Result<T, quick_protobuf::Error> {
    T::from_reader(&mut quick_protobuf::BytesReader::from_bytes(bytes), &bytes)
}

pub fn serialize_proto<T: quick_protobuf::MessageWrite + Sized>(
    msg: &T,
) -> Result<Bytes, quick_protobuf::Error> {
    let mut writer = BytesMut::new().writer();
    msg.write_message(&mut Writer::new(&mut writer))?;
    Ok(writer.into_inner().freeze())
}

