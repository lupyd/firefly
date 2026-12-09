//! Device proofs over real MLS groups (firefly-core clients against a fake JWKS on 127.0.0.1):
//! only payloads in the device proof domain are signed, and a proof verifies only for the
//! username whose current leaf holds the signing key.

use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{Arc, LazyLock},
};

use firefly_core::{
    DEVICE_PROOF_PREFIX, FireflyAuthTokenCallback, FireflyIdentity, FireflyMlsGroup,
    client::{FireflyClient, FireflyClientMlsConfig, load_client},
    config::{CIPHERSUITE, FireflyIdentityProvider},
    extension::{FireflyGroupExtension, FireflyGroupExtensionWrapper},
    jwk::{JsonWebKeys, ecdsa_to_jwk, generate_key},
    storage_provider::{
        FfiGroupStateStorage, FfiKeyPackageStorage, FfiPreSharedKeyStorage, MlsGroupStateStorage,
        MlsKeyPackageStorage, MlsPreSharedKeyStorage,
    },
    utils::get_current_timestamp_in_secs as now,
};
use firefly_protos::{
    firefly::{AuthToken, FireflyGroupMember, FireflyGroupRole, SignedToken},
    serialize_proto,
};
use mls_rs::{CipherSuiteProvider, CryptoProvider, ExtensionList, Group, extension::MlsExtension};
use p256::ecdsa::{Signature, SigningKey, signature::hazmat::PrehashSigner};
use sha2::Digest;
use zeroize::Zeroizing;

const DAY: u64 = 24 * 60 * 60;

struct Jwks {
    key: SigningKey,
    base: String,
}

/// One fake JWKS for the whole test binary.
static JWKS: LazyLock<Jwks> = LazyLock::new(|| {
    let key = generate_key().unwrap();
    let body =
        serde_json::to_string(&JsonWebKeys { keys: vec![ecdsa_to_jwk(key.verifying_key(), "k1")] }).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: max-age=3600\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        }
    });
    unsafe { std::env::set_var("FIREFLY_BASE_URL", &base) };
    Jwks { key, base }
});

fn jwks() -> &'static Jwks {
    &JWKS
}

async fn identity(user: &str, address_id: u64) -> FireflyIdentity {
    let cs = mls_rs_crypto_rustcrypto::RustCryptoProvider::default()
        .cipher_suite_provider(CIPHERSUITE)
        .unwrap();
    let (secret, public) = cs.signature_key_generate().await.unwrap();
    let token = AuthToken {
        username: user.into(),
        valid_until: now() + 30 * DAY,
        credential: public.as_bytes().to_vec().into(),
        address_id,
        device_id: 1,
    };
    let payload = serialize_proto(&token).unwrap().to_vec();
    let signature: Signature = jwks().key.sign_prehash(&sha2::Sha256::digest(&payload)).unwrap();
    let signed = SignedToken {
        kid: "k1".into(),
        payload: payload.into(),
        signature: signature.to_bytes().to_vec().into(),
    };
    let id = firefly_protos::firefly::FireflyIdentity {
        secret: secret.as_bytes().into(),
        public: public.as_bytes().into(),
        credential: serialize_proto(&signed).unwrap().to_vec().into(),
    };
    FireflyIdentity::from_vec(serialize_proto(&id).unwrap().to_vec()).unwrap()
}

#[derive(Default)]
struct Stores {
    kp: tokio::sync::Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

#[async_trait::async_trait]
impl MlsKeyPackageStorage for Stores {
    async fn insert(&self, id: Vec<u8>, data: Vec<u8>) -> bool {
        self.kp.lock().await.insert(id, data).is_none()
    }
    async fn delete(&self, id: Vec<u8>) -> bool {
        self.kp.lock().await.remove(&id).is_some()
    }
    async fn get(&self, id: Vec<u8>) -> Option<Vec<u8>> {
        self.kp.lock().await.get(&id).cloned()
    }
}

#[async_trait::async_trait]
impl MlsPreSharedKeyStorage for Stores {
    async fn get(&self, _id: Vec<u8>) -> Option<Vec<u8>> {
        None
    }
}

#[async_trait::async_trait]
impl MlsGroupStateStorage for Stores {
    async fn state(&self, _: Vec<u8>) -> Option<Zeroizing<Vec<u8>>> {
        None
    }
    async fn epoch(&self, _: Vec<u8>, _: u64) -> Option<Zeroizing<Vec<u8>>> {
        None
    }
    async fn write(
        &self,
        _: Vec<u8>,
        _: Zeroizing<Vec<u8>>,
        _: HashMap<u64, Zeroizing<Vec<u8>>>,
        _: HashMap<u64, Zeroizing<Vec<u8>>>,
    ) -> bool {
        true
    }
    async fn max_epoch_id(&self, _: Vec<u8>) -> Option<u64> {
        None
    }
}

fn client(identity: FireflyIdentity) -> FireflyClient {
    let s = Arc::new(Stores::default());
    load_client(
        identity,
        FfiKeyPackageStorage::new(s.clone() as Arc<dyn MlsKeyPackageStorage>),
        FfiGroupStateStorage::new(s.clone() as Arc<dyn MlsGroupStateStorage>),
        FfiPreSharedKeyStorage::new(s as Arc<dyn MlsPreSharedKeyStorage>),
        FireflyIdentityProvider::new(jwks().base.clone().into()),
    )
    .unwrap()
}

struct NoToken;

#[async_trait::async_trait]
impl FireflyAuthTokenCallback for NoToken {
    async fn token(&self) -> anyhow::Result<String> {
        anyhow::bail!("these tests never reach the server")
    }
}

fn wrap(group: Group<FireflyClientMlsConfig>) -> FireflyMlsGroup {
    FireflyMlsGroup::new(1, group, jwks().base.clone().into(), Arc::new(NoToken))
}

type G = Group<FireflyClientMlsConfig>;

struct Members {
    alice: FireflyIdentity,
    bob: FireflyIdentity,
    owner_group: G,
    alice_group: G,
    bob_group: G,
}

/// A group of owner, alice and bob, each with one device.
async fn members() -> Members {
    jwks();
    let owner = client(identity("owner", 1).await);
    let alice = identity("alice", 2).await;
    let bob = identity("bob", 3).await;
    let (alice_client, bob_client) = (client(alice.clone()), client(bob.clone()));

    let mut ext = FireflyGroupExtensionWrapper::new(Default::default());
    ext.update_group("g".into(), firefly_core::config::DEFAULT_GROUP_PERMISSIONS);
    ext.update_role(FireflyGroupRole { id: 1, name: "owner".into(), permissions: u32::MAX, color: 0 });
    ext.update_member(FireflyGroupMember { username: "owner".into(), role: 1 });
    let mut extensions = ExtensionList::new();
    extensions.set(FireflyGroupExtension::new(ext).unwrap().into_extension().unwrap());

    let mut owner_group = owner.create_group(extensions, Default::default(), None).await.unwrap();
    let mut key_packages = Vec::new();
    for c in [&alice_client, &bob_client] {
        key_packages.push(c.generate_key_package_message(Default::default(), Default::default(), None).await.unwrap());
    }
    let mut builder = owner_group.commit_builder();
    for kp in key_packages {
        builder = builder.add_member(kp).unwrap();
    }
    let commit = builder.build().await.unwrap();
    owner_group.apply_pending_commit().await.unwrap();
    let welcome = &commit.welcome_messages[0];
    let alice_group = alice_client.join_group(None, welcome, None).await.unwrap().0;
    let bob_group = bob_client.join_group(None, welcome, None).await.unwrap().0;
    Members { alice, bob, owner_group, alice_group, bob_group }
}

fn payload(nonce: &str) -> Vec<u8> {
    let mut p = DEVICE_PROOF_PREFIX.to_vec();
    p.extend_from_slice(format!("https://host.example\n{nonce}\nlupyd-g-1").as_bytes());
    p
}

#[tokio::test]
async fn signs_only_payloads_in_the_device_proof_domain() {
    let m = members().await;
    let alice = wrap(m.alice_group);
    for refused in [
        &b""[..],
        b"gopala-monitor-v1",
        b"gopala-monitor-v2\nhttps://host.example",
        b"xgopala-monitor-v1\n",
        b"\x08MLS 1.0 FramedContentTBS",
    ] {
        let err = alice.sign_device_proof(&m.alice, refused).await.unwrap_err();
        assert!(err.to_string().contains("device proof prefix"), "{err:?}");
    }
    assert!(alice.sign_device_proof(&m.alice, DEVICE_PROOF_PREFIX).await.is_ok());

    // A signature by alice's key over bytes outside the domain never verifies as a proof.
    let cs = mls_rs_crypto_rustcrypto::RustCryptoProvider::default().cipher_suite_provider(CIPHERSUITE).unwrap();
    let credential = alice.sign_device_proof(&m.alice, &payload("n")).await.unwrap().credential;
    let outside = b"gopala-monitor-v2\nhttps://host.example\nn\nlupyd-g-1";
    let signature = cs.sign(m.alice.secret(), outside).await.unwrap();
    assert!(!wrap(m.owner_group).verify_device_proof("alice", &credential, outside, &signature).await);
}

#[tokio::test]
async fn a_members_own_proof_verifies() {
    let m = members().await;
    let p = payload("n1");
    let proof = wrap(m.alice_group).sign_device_proof(&m.alice, &p).await.unwrap();
    assert!(wrap(m.owner_group).verify_device_proof("alice", &proof.credential, &p, &proof.signature).await);
    assert!(wrap(m.bob_group).verify_device_proof("alice", &proof.credential, &p, &proof.signature).await);
}

#[tokio::test]
async fn another_members_credential_does_not_verify() {
    let m = members().await;
    let p = payload("n2");
    let alice_proof = wrap(m.alice_group).sign_device_proof(&m.alice, &p).await.unwrap();
    let bob_proof = wrap(m.bob_group).sign_device_proof(&m.bob, &p).await.unwrap();
    let owner = wrap(m.owner_group);
    // alice's signature presented with bob's credential, under either name
    assert!(!owner.verify_device_proof("alice", &bob_proof.credential, &p, &alice_proof.signature).await);
    assert!(!owner.verify_device_proof("bob", &bob_proof.credential, &p, &alice_proof.signature).await);
    // alice's real proof claimed for bob
    assert!(!owner.verify_device_proof("bob", &alice_proof.credential, &p, &alice_proof.signature).await);
    // a key that is no leaf of the group
    let stranger = identity("alice", 9).await.signing_identity().signature_key.to_vec();
    assert!(!owner.verify_device_proof("alice", &stranger, &p, &alice_proof.signature).await);
}

#[tokio::test]
async fn a_removed_member_does_not_verify() {
    let mut m = members().await;
    let p = payload("n3");
    let proof = wrap(m.bob_group).sign_device_proof(&m.bob, &p).await.unwrap();
    let bob_leaf = m
        .owner_group
        .roster()
        .members_iter()
        .find(|x| x.signing_identity.signature_key.as_bytes() == proof.credential.as_slice())
        .unwrap()
        .index;
    m.owner_group.commit_builder().remove_member(bob_leaf).unwrap().build().await.unwrap();
    m.owner_group.apply_pending_commit().await.unwrap();

    // alice hasn't seen the removal yet: bob is still in her roster
    assert!(wrap(m.alice_group).verify_device_proof("bob", &proof.credential, &p, &proof.signature).await);
    assert!(!wrap(m.owner_group).verify_device_proof("bob", &proof.credential, &p, &proof.signature).await);
}

#[tokio::test]
async fn a_tampered_proof_does_not_verify() {
    let m = members().await;
    let p = payload("n4");
    let proof = wrap(m.alice_group).sign_device_proof(&m.alice, &p).await.unwrap();
    let owner = wrap(m.owner_group);

    let mut tampered = p.clone();
    *tampered.last_mut().unwrap() ^= 1;
    assert!(!owner.verify_device_proof("alice", &proof.credential, &tampered, &proof.signature).await);
    assert!(!owner.verify_device_proof("alice", &proof.credential, &payload("n5"), &proof.signature).await);

    let mut signature = proof.signature.clone();
    *signature.last_mut().unwrap() ^= 1;
    assert!(!owner.verify_device_proof("alice", &proof.credential, &p, &signature).await);
    assert!(owner.verify_device_proof("alice", &proof.credential, &p, &proof.signature).await);
}

#[tokio::test]
async fn signs_only_with_the_key_of_its_own_leaf() {
    let m = members().await;
    let err = wrap(m.alice_group).sign_device_proof(&m.bob, &payload("n6")).await.unwrap_err();
    assert!(err.to_string().contains("another signature key"), "{err:?}");
}
