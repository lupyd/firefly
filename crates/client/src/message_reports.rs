//! Reporting a message to the server's moderators (`POST /message/report`).
//!
//! The device sends the reported message as it stored it after decrypting (the serialized
//! `UserMessageInner` or `GroupMessageInner`), plus any other messages of the chat the user chose
//! to include. That plaintext leaves end-to-end encryption on purpose: moderators have to read it.
//! The server checks each message against the hash its sender uploaded with it, so it can tell a
//! genuine report from an edited one; nothing here has to be trusted by the server.

use anyhow::Context;
use firefly_protos::{deserialize_proto, firefly, serialize_proto};

use crate::db::{group_messages::GroupMessagesStore, messages::MessagesStore};
use crate::utils::HTTP_CLIENT;

/// What the user is reporting. `context_ids` are other messages of the same chat to include
/// (earlier messages, edits of the reported one); ids this device doesn't have are skipped.
#[derive(Debug, Clone)]
pub struct MessageReportRequest {
    pub kind: u32,
    /// Direct messages: the other user. Groups: ignored (the sender comes from the message).
    pub other: String,
    pub group_id: u64,
    pub message_id: u64,
    pub context_ids: Vec<u64>,
    pub reason: u32,
    pub comment: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageReportOutcome {
    pub report_id: u64,
    /// `firefly_protos::MESSAGE_REPORT_PROOF_*`.
    pub proof: u32,
}

/// A message as a client stored it: its id, its sender and its decrypted bytes.
pub struct StoredMessage {
    pub id: u64,
    pub sent_by_other: bool,
    pub sender: String,
    pub content: Vec<u8>,
}

/// Checks the request and returns the context ids to look up: without the reported one, without
/// duplicates, at most `MESSAGE_REPORT_MAX_CONTEXT` (the ones closest to the reported message).
pub fn validate(request: &MessageReportRequest, my_username: &str) -> anyhow::Result<Vec<u64>> {
    anyhow::ensure!(
        request.reason <= firefly_protos::MESSAGE_REPORT_REASON_MAX,
        "unknown report reason {}",
        request.reason
    );
    anyhow::ensure!(
        request.comment.chars().count() <= firefly_protos::MESSAGE_REPORT_MAX_COMMENT_CHARS,
        "the comment is longer than {} characters",
        firefly_protos::MESSAGE_REPORT_MAX_COMMENT_CHARS
    );
    match request.kind {
        firefly_protos::MESSAGE_REPORT_KIND_DIRECT => {
            anyhow::ensure!(!request.other.is_empty(), "the chat to report from is missing");
            anyhow::ensure!(request.other != my_username, "you can't report your own messages");
        }
        firefly_protos::MESSAGE_REPORT_KIND_GROUP => {
            anyhow::ensure!(request.group_id != 0, "the group to report from is missing");
        }
        kind => anyhow::bail!("unknown report kind {kind}"),
    }
    let mut ids: Vec<u64> = request
        .context_ids
        .iter()
        .copied()
        .filter(|id| *id != 0 && *id != request.message_id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() > firefly_protos::MESSAGE_REPORT_MAX_CONTEXT {
        // Message ids are timestamps: keep the ones nearest the reported message.
        ids.sort_by_key(|id| id.abs_diff(request.message_id));
        ids.truncate(firefly_protos::MESSAGE_REPORT_MAX_CONTEXT);
        ids.sort_unstable();
    }
    Ok(ids)
}

/// Builds the report from the messages a client looked up, and sends it.
pub async fn send_report(
    base_url: &str,
    token: &str,
    my_username: &str,
    request: &MessageReportRequest,
    reported: StoredMessage,
    context: Vec<StoredMessage>,
) -> anyhow::Result<MessageReportOutcome> {
    anyhow::ensure!(
        reported.sent_by_other && reported.sender != my_username,
        "you can't report your own messages"
    );
    let is_group = request.kind == firefly_protos::MESSAGE_REPORT_KIND_GROUP;
    let report = firefly::MessageReport {
        kind: request.kind,
        group_id: if is_group { request.group_id } else { 0 },
        reported_username: if is_group { reported.sender.clone() } else { request.other.clone() }.into(),
        reported: Some(item(reported)),
        context: context.into_iter().map(item).collect(),
        reason: request.reason,
        comment: request.comment.clone().into(),
    };

    let response = HTTP_CLIENT
        .post(format!("{base_url}/message/report"))
        .bearer_auth(token)
        .body(serialize_proto(&report)?)
        .send()
        .await?;
    let status = response.status();
    let body = response.bytes().await?;
    if !status.is_success() {
        let text = String::from_utf8_lossy(&body);
        anyhow::bail!(
            "{}",
            if text.trim().is_empty() {
                format!("reporting the message failed [{status}]")
            } else {
                text.into_owned()
            }
        );
    }
    let accepted = deserialize_proto::<firefly::MessageReportAccepted>(&body)
        .context("unexpected answer to the report")?;
    Ok(MessageReportOutcome { report_id: accepted.report_id, proof: accepted.proof })
}

/// The native client: direct messages from the store the app keeps them in (`on_message` hands
/// them to the app), group messages from the client's own store.
pub(crate) async fn report_message(
    base_url: &str,
    token: &str,
    my_username: &str,
    messages_store: &MessagesStore,
    group_messages_store: &GroupMessagesStore,
    request: &MessageReportRequest,
) -> anyhow::Result<MessageReportOutcome> {
    let context_ids = validate(request, my_username)?;
    let (reported, context) = if request.kind == firefly_protos::MESSAGE_REPORT_KIND_GROUP {
        let load = |id: u64| async move {
            anyhow::Ok(group_messages_store.get_message(request.group_id, id).await?.map(|m| StoredMessage {
                id: m.id,
                sent_by_other: m.by != my_username,
                sender: m.by,
                content: m.message,
            }))
        };
        let reported = load(request.message_id).await?.context("this message is not on this device")?;
        let mut context = Vec::with_capacity(context_ids.len());
        for id in context_ids {
            if let Some(m) = load(id).await? {
                context.push(m);
            }
        }
        (reported, context)
    } else {
        let other = request.other.as_str();
        let load = |id: u64| async move {
            anyhow::Ok(messages_store.get_user_message(other, id).await?.map(|m| StoredMessage {
                id: m.id,
                sent_by_other: m.sent_by_other,
                sender: if m.sent_by_other { other.to_string() } else { my_username.to_string() },
                content: m.message,
            }))
        };
        let reported = load(request.message_id).await?.context("this message is not on this device")?;
        let mut context = Vec::with_capacity(context_ids.len());
        for id in context_ids {
            if let Some(m) = load(id).await? {
                context.push(m);
            }
        }
        (reported, context)
    };
    send_report(base_url, token, my_username, request, reported, context).await
}

fn item(message: StoredMessage) -> firefly::MessageReportItem<'static> {
    firefly::MessageReportItem { message_id: message.id, content: message.content.into() }
}
