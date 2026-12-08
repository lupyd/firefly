//! Message reports end to end: real clients send direct and group messages through the server,
//! the recipient reports them, and a moderator reads and resolves the reports through the admin
//! API. Needs a running test server (FIREFLY_BASE_URL, see `.env.test`); skipped otherwise.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;

use firefly_client::callbacks::FireflyWsClientCallback;
use firefly_client::db::{
    group_messages::GroupMessage,
    messages::{MessagesStore, UserMessage},
};
use firefly_client::message_reports::{MessageReportRequest, StoredMessage, send_report};
use firefly_client::websocket::FireflyWsClient;
use firefly_protos::{
    MESSAGE_REPORT_KIND_DIRECT, MESSAGE_REPORT_KIND_GROUP, MESSAGE_REPORT_PROOF_MISMATCH,
    MESSAGE_REPORT_PROOF_VERIFIED, MESSAGE_REPORT_REASON_HARASSMENT, MESSAGE_REPORT_REASON_SPAM,
    MESSAGE_REPORT_STATUS_ACTIONED, deserialize_proto,
    firefly::{self, MessagePayload, mod_GroupMessageInner, mod_UserMessageInner},
    serialize_proto,
};

struct TestCallbacks {
    name: String,
    /// Like the apps, the test keeps received direct messages in its own store.
    direct_messages: Arc<MessagesStore>,
    message_tx: mpsc::Sender<UserMessage>,
    group_message_tx: mpsc::Sender<GroupMessage>,
}

#[async_trait]
impl FireflyWsClientCallback for TestCallbacks {
    fn name(&self) -> &str {
        &self.name
    }

    async fn get_access_token(&self) -> Option<String> {
        // EMULATOR_MODE: the token is the username.
        Some(self.name.clone())
    }

    async fn on_message(&self, message: UserMessage) {
        if !message.sent_by_other && self.direct_messages.has_user_message(message.id).await.unwrap_or(false) {
            return;
        }
        let _ = self.direct_messages.insert_user_message(message.clone()).await;
        let _ = self.message_tx.send(message).await;
    }

    async fn on_group_message(&self, group_message: GroupMessage) {
        let _ = self.group_message_tx.send(group_message).await;
    }
}

struct TestUser {
    name: String,
    client: Arc<FireflyWsClient>,
    direct_messages: Arc<MessagesStore>,
    messages: mpsc::Receiver<UserMessage>,
    group_messages: mpsc::Receiver<GroupMessage>,
}

async fn server() -> Option<(String, String)> {
    let _ = std::fs::create_dir_all("/tmp/firefly");
    dotenv::from_filename(".env.test").ok();
    dotenv::from_filename("../../.env.test").ok();
    let base_url = std::env::var("FIREFLY_BASE_URL").ok()?;
    let ws_url = base_url.replace("http://", "ws://").replace("https://", "wss://");
    let probe = reqwest::Client::builder().timeout(Duration::from_secs(1)).build().ok()?;
    if probe.get(format!("{base_url}/jwks.json")).send().await.is_err() {
        println!("Skipping: the test server at {base_url} is unreachable.");
        return None;
    }
    firefly_client::init_logger("/tmp/firefly/test_reports.log".to_string());
    Some((base_url, ws_url))
}

async fn new_user(prefix: &str, run: u32, dir: &str, base_url: &str, ws_url: &str) -> TestUser {
    let name = format!("{prefix}_rep_{run}");
    let (message_tx, messages) = mpsc::channel(100);
    let (group_message_tx, group_messages) = mpsc::channel(100);
    let direct_messages = Arc::new(
        MessagesStore::from_path(format!("{dir}/{prefix}_user_messages.db")).await.expect("direct message store"),
    );
    let callbacks =
        TestCallbacks { name: name.clone(), direct_messages: direct_messages.clone(), message_tx, group_message_tx };
    let client = Arc::new(
        FireflyWsClient::create(
            base_url.to_string(),
            ws_url.to_string(),
            1000,
            Box::new(callbacks),
            format!("{dir}/{prefix}.db"),
            5000,
        )
        .await
        .expect("create client"),
    );
    let init = client.clone();
    tokio::spawn(async move {
        let _ = init.initialize_with_retrying().await;
    });
    for _ in 0..60 {
        if client.is_initialized() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(client.is_initialized(), "{name} did not initialize");
    TestUser { name, client, direct_messages, messages, group_messages }
}

fn dm(text: &str) -> Vec<u8> {
    serialize_proto(&firefly::UserMessageInner {
        message: mod_UserMessageInner::OneOfmessage::messagePayload(MessagePayload {
            text: text.into(),
            files: None,
            ext: firefly::mod_MessagePayload::OneOfext::None,
            message_type: 0,
        }),
        nonce: rand::random(),
        message_type: 0,
    })
    .expect("serialize")
    .to_vec()
}

fn group_text(text: &str) -> Vec<u8> {
    serialize_proto(&firefly::GroupMessageInner {
        channelId: 0,
        message: mod_GroupMessageInner::OneOfmessage::messagePayload(MessagePayload {
            text: text.into(),
            files: None,
            ext: firefly::mod_MessagePayload::OneOfext::None,
            message_type: 0,
        }),
        message_type: 0,
    })
    .expect("serialize")
    .to_vec()
}

/// Waits for the direct message from `from` whose text contains `text`.
async fn receive_dm(user: &mut TestUser, from: &str, text: &str) -> UserMessage {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let m = tokio::time::timeout_at(deadline, user.messages.recv())
            .await
            .unwrap_or_else(|_| panic!("{} never received {text:?}", user.name))
            .expect("channel closed");
        if m.other == from && m.sent_by_other && String::from_utf8_lossy(&m.message).contains(text) {
            return m;
        }
    }
}

async fn receive_group(user: &mut TestUser, group_id: u64, text: &str) -> GroupMessage {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let m = tokio::time::timeout_at(deadline, user.group_messages.recv())
            .await
            .unwrap_or_else(|_| panic!("{} never received {text:?}", user.name))
            .expect("channel closed");
        if m.group_id == group_id && String::from_utf8_lossy(&m.message).contains(text) {
            return m;
        }
    }
}

fn admin_token() -> String {
    std::env::var("SECRET_ADMIN_TOKEN").unwrap_or_else(|_| "secret_admin_token".into())
}

async fn admin_reports(base_url: &str, query: &str) -> Vec<firefly::MessageReportRecord<'static>> {
    let response = reqwest::Client::new()
        .get(format!("{base_url}/admin/messageReports?{query}"))
        .header("Authorization", admin_token())
        .send()
        .await
        .expect("list reports");
    assert!(response.status().is_success(), "list reports: {}", response.status());
    let bytes = response.bytes().await.expect("body");
    let records = deserialize_proto::<firefly::MessageReportRecords>(&bytes).expect("records");
    records
        .reports
        .into_iter()
        .map(|r| firefly::MessageReportRecord {
            reporter: r.reporter.into_owned().into(),
            reported: r.reported.into_owned().into(),
            content: r.content.into_owned().into(),
            context: r
                .context
                .into_iter()
                .map(|c| firefly::MessageReportContextRecord {
                    message_id: c.message_id,
                    sender: c.sender.into_owned().into(),
                    content: c.content.into_owned().into(),
                    proof: c.proof,
                })
                .collect(),
            comment: r.comment.into_owned().into(),
            reviewed_by: r.reviewed_by.into_owned().into(),
            resolution_note: r.resolution_note.into_owned().into(),
            ..r
        })
        .collect()
}

async fn find_report(base_url: &str, id: u64) -> firefly::MessageReportRecord<'static> {
    admin_reports(base_url, "limit=100")
        .await
        .into_iter()
        .find(|r| r.id == id)
        .unwrap_or_else(|| panic!("report {id} is not listed"))
}

#[tokio::test]
async fn direct_and_group_messages_can_be_reported_and_reviewed() {
    let Some((base_url, ws_url)) = server().await else {
        println!("Skipping: FIREFLY_BASE_URL is not set.");
        return;
    };
    let run = rand::random::<u32>();
    let dir = format!("/tmp/firefly/reports_{run}");
    let _ = std::fs::create_dir_all(&dir);

    let mut alice = new_user("alice", run, &dir, &base_url, &ws_url).await;
    let mut bob = new_user("bob", run, &dir, &base_url, &ws_url).await;
    let carol = new_user("carol", run, &dir, &base_url, &ws_url).await;

    // --- Direct messages -------------------------------------------------------------------
    // Like the apps, the sender keeps what it sent.
    let sent = alice.client.encrypt_and_send(bob.name.clone(), dm("first, harmless")).await.expect("send 1");
    alice.direct_messages.insert_user_message(sent).await.expect("store sent 1");
    let first = receive_dm(&mut bob, &alice.name, "first, harmless").await;
    let sent = alice.client.encrypt_and_send(bob.name.clone(), dm("second, abusive")).await.expect("send 2");
    alice.direct_messages.insert_user_message(sent).await.expect("store sent 2");
    let abusive = receive_dm(&mut bob, &alice.name, "second, abusive").await;

    let direct = MessageReportRequest {
        kind: MESSAGE_REPORT_KIND_DIRECT,
        other: alice.name.clone(),
        group_id: 0,
        message_id: abusive.id,
        context_ids: vec![first.id],
        reason: MESSAGE_REPORT_REASON_HARASSMENT,
        comment: "keeps doing this".into(),
    };
    let outcome = bob.client.report_message(&direct, &bob.direct_messages).await.expect("bob reports alice");
    assert_eq!(outcome.proof, MESSAGE_REPORT_PROOF_VERIFIED, "a genuine direct message verifies");

    let record = find_report(&base_url, outcome.report_id).await;
    assert_eq!(record.reporter, bob.name.as_str());
    assert_eq!(record.reported, alice.name.as_str());
    assert_eq!(record.kind, MESSAGE_REPORT_KIND_DIRECT);
    assert_eq!(record.message_id, abusive.id);
    assert_eq!(record.content.as_ref(), abusive.message.as_slice(), "moderators get the plaintext");
    assert_eq!(record.reason, MESSAGE_REPORT_REASON_HARASSMENT);
    assert_eq!(record.comment, "keeps doing this");
    assert_eq!(record.context.len(), 1);
    assert_eq!(record.context[0].message_id, first.id);
    assert_eq!(record.context[0].sender, alice.name.as_str());
    assert_eq!(record.context[0].proof, MESSAGE_REPORT_PROOF_VERIFIED);

    // A reporter who changes the text is caught.
    let mut forged = abusive.message.clone();
    forged.extend_from_slice(b" and worse");
    let forged_outcome = send_report(
        &base_url,
        &bob.name,
        &bob.name,
        &direct,
        StoredMessage { id: abusive.id, sent_by_other: true, sender: alice.name.clone(), content: forged },
        Vec::new(),
    )
    .await
    .expect("forged report is stored");
    assert_eq!(forged_outcome.proof, MESSAGE_REPORT_PROOF_MISMATCH);
    assert_eq!(forged_outcome.report_id, outcome.report_id, "reporting again updates the report");

    // Nobody can report their own message, through the client or straight to the server.
    let own = MessageReportRequest { other: bob.name.clone(), ..direct.clone() };
    let own_err = alice.client.report_message(&own, &alice.direct_messages).await.expect_err("alice's copy is her own message");
    assert!(own_err.to_string().contains("own"), "unexpected error: {own_err}");
    let own_direct = send_report(
        &base_url,
        &alice.name,
        &alice.name,
        &MessageReportRequest { other: bob.name.clone(), ..direct.clone() },
        StoredMessage { id: abusive.id, sent_by_other: true, sender: bob.name.clone(), content: abusive.message.clone() },
        Vec::new(),
    )
    .await;
    assert!(own_direct.is_err(), "the server knows alice sent it: {own_direct:?}");

    // --- Group messages --------------------------------------------------------------------
    let group = alice.client.create_group("Reports".into(), "".into(), 0).await.expect("create group");
    alice.client.add_group_member(group.id, bob.name.clone(), 0).await.expect("add bob");
    bob.client.check_setup().await.expect("bob joins");

    alice
        .client
        .encrypt_and_send_group_with_type(group.id, group_text("group spam"), 0)
        .await
        .expect("group send");
    let spam = receive_group(&mut bob, group.id, "group spam").await;
    assert_eq!(spam.by, alice.name);

    let group_request = MessageReportRequest {
        kind: MESSAGE_REPORT_KIND_GROUP,
        other: String::new(),
        group_id: group.id,
        message_id: spam.id,
        context_ids: Vec::new(),
        reason: MESSAGE_REPORT_REASON_SPAM,
        comment: String::new(),
    };
    let group_outcome = bob.client.report_message(&group_request, &bob.direct_messages).await.expect("bob reports group message");
    assert_eq!(group_outcome.proof, MESSAGE_REPORT_PROOF_VERIFIED, "a genuine group message verifies");
    let group_record = find_report(&base_url, group_outcome.report_id).await;
    assert_eq!(group_record.kind, MESSAGE_REPORT_KIND_GROUP);
    assert_eq!(group_record.group_id, group.id);
    assert_eq!(group_record.reported, alice.name.as_str(), "the sender comes from the server's record");
    assert_eq!(group_record.content.as_ref(), spam.message.as_slice());

    // Bob can't pin the message on carol: the server's record names alice.
    let blamed = send_report(
        &base_url,
        &bob.name,
        &bob.name,
        &group_request,
        StoredMessage { id: spam.id, sent_by_other: true, sender: carol.name.clone(), content: spam.message.clone() },
        Vec::new(),
    )
    .await
    .expect("report stored");
    assert_eq!(find_report(&base_url, blamed.report_id).await.reported, alice.name.as_str());

    // Carol isn't in the group.
    let outsider = send_report(
        &base_url,
        &carol.name,
        &carol.name,
        &group_request,
        StoredMessage { id: spam.id, sent_by_other: true, sender: alice.name.clone(), content: spam.message.clone() },
        Vec::new(),
    )
    .await;
    assert!(outsider.is_err(), "non-members can't report group messages");

    // --- Review ----------------------------------------------------------------------------
    let unauthorized = reqwest::Client::new()
        .get(format!("{base_url}/admin/messageReports"))
        .bearer_auth(&bob.name)
        .send()
        .await
        .expect("request");
    assert!(!unauthorized.status().is_success(), "users can't list reports");

    let resolution = firefly::MessageReportResolution {
        report_id: group_outcome.report_id,
        status: MESSAGE_REPORT_STATUS_ACTIONED,
        reviewed_by: "moderator".into(),
        note: "warned".into(),
    };
    let response = reqwest::Client::new()
        .post(format!("{base_url}/admin/messageReports/resolve"))
        .header("Authorization", admin_token())
        .body(serialize_proto(&resolution).expect("serialize").to_vec())
        .send()
        .await
        .expect("resolve");
    assert!(response.status().is_success(), "resolve: {}", response.status());
    let actioned = admin_reports(&base_url, &format!("status={MESSAGE_REPORT_STATUS_ACTIONED}&limit=100")).await;
    let resolved = actioned.iter().find(|r| r.id == group_outcome.report_id).expect("listed as actioned");
    assert_eq!(resolved.reviewed_by, "moderator");
    assert_eq!(resolved.resolution_note, "warned");
    assert!(!actioned.iter().any(|r| r.id == outcome.report_id), "the direct report is still pending");

    let _ = std::fs::remove_dir_all(dir);
}
