//! Device proofs (Gopala's `/monitor` sign-in) over real MLS groups made through a live server:
//! a member's device signs only device-proof payloads, every other member's device verifies the
//! proof against its own copy of the roster, and nothing verifies for another username, a
//! changed payload, a device outside the group or a member who has been removed.
//!
//! Runs against a local server (EMULATOR_MODE: token == username):
//!   FIREFLY_BASE_URL=http://127.0.0.1:39209 EMULATOR_MODE=true cargo test -p firefly-client \
//!     --features test-hooks --test device_proof_live_test -- --test-threads=1

use async_trait::async_trait;
use firefly_client::callbacks::FireflyWsClientCallback;
use firefly_client::db::{group_messages::GroupMessage, messages::UserMessage};
use firefly_client::websocket::FfiFireflyWsClient;
use std::time::Duration;
use tokio::sync::mpsc;

struct Cb {
    name: String,
    joined_tx: mpsc::UnboundedSender<u64>,
}

#[async_trait]
impl FireflyWsClientCallback for Cb {
    fn name(&self) -> &str {
        &self.name
    }
    async fn get_access_token(&self) -> Option<String> {
        Some(self.name.clone())
    }
    async fn on_message(&self, _m: UserMessage) {}
    async fn on_group_message(&self, _m: GroupMessage) {}
    async fn on_group_joined(&self, group_id: u64) {
        let _ = self.joined_tx.send(group_id);
    }
}

struct Peer {
    name: String,
    client: FfiFireflyWsClient,
    joined_rx: mpsc::UnboundedReceiver<u64>,
}

async fn peer(label: &str, base: &str) -> Peer {
    let name = format!("{label}_dp_{}", rand::random::<u32>());
    let dir = format!("/tmp/firefly/device_proof_{name}");
    std::fs::create_dir_all(&dir).unwrap();
    let db = format!("{dir}/client.db");
    let ws = std::env::var("FIREFLY_WS_URL").unwrap_or_else(|_| base.replace("http://", "ws://"));
    let (joined_tx, joined_rx) = mpsc::unbounded_channel();
    let cb = Cb { name: name.clone(), joined_tx };
    let client = FfiFireflyWsClient::create(base.into(), ws, 1000, Box::new(cb), db, 5000).await.expect("create client");
    let c2 = client.clone();
    tokio::spawn(async move {
        let _ = c2.initialize_with_retrying().await;
    });
    for _ in 0..120 {
        if client.is_initialized() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(client.is_initialized(), "{name} did not initialize");
    Peer { name, client, joined_rx }
}

async fn joined(peer: &mut Peer, group: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        match tokio::time::timeout_at(deadline, peer.joined_rx.recv()).await {
            Ok(Some(g)) if g == group => return,
            Ok(Some(_)) => continue,
            _ => panic!("{} did not join group {group}", peer.name),
        }
    }
}

/// What Gopala's host signs a challenge into: prefix, origin, base64 nonce, conversation.
fn payload(group: u64, nonce: &str) -> Vec<u8> {
    format!("gopala-monitor-v1\nhttp://127.0.0.1:60901\n{nonce}\nlupyd-g-{group}").into_bytes()
}

/// Polls until `check` holds: a member's device learns of commits asynchronously.
async fn until(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..120 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("{what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn device_proofs_verify_for_members_only_over_real_groups() {
    let Ok(base) = std::env::var("FIREFLY_BASE_URL") else {
        eprintln!("FIREFLY_BASE_URL not set: skipping (needs a server with EMULATOR_MODE=true)");
        return;
    };
    let (alice, mut bob, carol) = (peer("alice", &base).await, peer("bob", &base).await, peer("carol", &base).await);

    let g = alice.client.create_group("workflow".into(), "".into(), 0).await.expect("group").id;
    alice.client.add_group_member(g, bob.name.clone(), 0).await.expect("add bob");
    joined(&mut bob, g).await;

    // Each member's device signs; the other verifies against its own roster.
    let p = payload(g, "bm9uY2Ux");
    let by_bob = bob.client.sign_device_proof(g, &p).await.expect("bob signs");
    let by_alice = alice.client.sign_device_proof(g, &p).await.expect("alice signs");
    assert_ne!(by_bob.credential, by_alice.credential, "each device has its own leaf key");
    until("alice verifies bob's proof", async || {
        alice.client.verify_device_proof(g, &bob.name, &by_bob.credential, &p, &by_bob.signature).await.unwrap()
    })
    .await;
    assert!(bob.client.verify_device_proof(g, &alice.name, &by_alice.credential, &p, &by_alice.signature).await.unwrap());
    // A device verifies its own proof too (a host checking its own bot).
    assert!(bob.client.verify_device_proof(g, &bob.name, &by_bob.credential, &p, &by_bob.signature).await.unwrap());

    // Not for another username, another payload, or another member's key.
    assert!(!alice.client.verify_device_proof(g, &alice.name, &by_bob.credential, &p, &by_bob.signature).await.unwrap());
    let other = payload(g, "bm9uY2Uy");
    assert!(!alice.client.verify_device_proof(g, &bob.name, &by_bob.credential, &other, &by_bob.signature).await.unwrap());
    assert!(!alice.client.verify_device_proof(g, &bob.name, &by_alice.credential, &p, &by_alice.signature).await.unwrap());
    let mut flipped = by_bob.signature.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 1;
    assert!(!alice.client.verify_device_proof(g, &bob.name, &by_bob.credential, &p, &flipped).await.unwrap());

    // Only the device-proof domain is signed: never arbitrary bytes (MLS content).
    assert!(bob.client.sign_device_proof(g, b"MLS 1.0 anything").await.is_err());
    assert!(bob.client.sign_device_proof(g, b"gopala-monitor-v2\nx").await.is_err());

    // A device outside the group can't sign for it, and its proof from its own group doesn't
    // verify in this one under any name.
    assert!(carol.client.sign_device_proof(g, &p).await.is_err());
    let own = carol.client.create_group("elsewhere".into(), "".into(), 0).await.expect("carol's group").id;
    let by_carol = carol.client.sign_device_proof(own, &p).await.expect("carol signs in her group");
    for name in [&carol.name, &alice.name, &bob.name] {
        assert!(!alice.client.verify_device_proof(g, name, &by_carol.credential, &p, &by_carol.signature).await.unwrap());
    }

    // Removed: bob's proof stops verifying once the roster no longer has him.
    alice.client.kick_group_member(g, bob.name.clone()).await.expect("kick bob");
    until("bob's proof stops verifying after he's removed", async || {
        !alice.client.verify_device_proof(g, &bob.name, &by_bob.credential, &p, &by_bob.signature).await.unwrap()
    })
    .await;
    assert!(alice.client.verify_device_proof(g, &alice.name, &by_alice.credential, &p, &by_alice.signature).await.unwrap());
}
