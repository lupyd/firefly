//! Device proofs: a group member's device signs bytes outside MLS with its MLS signature key, so
//! a third party that shares the group (e.g. a Gopala monitor host) can tell which member's
//! device it is talking to without that device sending any reusable credential.
//!
//! The key also signs MLS content, so it only ever signs payloads that start with
//! [`DEVICE_PROOF_PREFIX`]. MLS signs `SignContent { label: "MLS 1.0 " + label, content }`, whose
//! encoding starts with the label's variable-length size: the prefix's first bytes would read as
//! a size of 10095 followed by "pala-mon…", never "MLS 1.0 ", so a device proof can't be taken
//! for anything MLS signed, nor the other way round.

use crate::config::{CIPHERSUITE, FireflyCredential};
use crate::rules::does_signing_identity_has_this_username;
use mls_rs::crypto::{SignaturePublicKey, SignatureSecretKey};
use mls_rs::group::Member;
use mls_rs::{CipherSuiteProvider, CryptoProvider};
use mls_rs_crypto_rustcrypto::RustCryptoProvider;

/// Every device proof payload starts with exactly these bytes.
pub const DEVICE_PROOF_PREFIX: &[u8] = b"gopala-monitor-v1\n";

/// A device's signature over a device proof payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceProof {
    /// The signature public key of the device's leaf in the group (opaque bytes).
    pub credential: Vec<u8>,
    pub signature: Vec<u8>,
}

pub fn has_prefix(payload: &[u8]) -> bool {
    payload.starts_with(DEVICE_PROOF_PREFIX)
}

fn cipher_suite() -> anyhow::Result<<RustCryptoProvider as CryptoProvider>::CipherSuiteProvider> {
    RustCryptoProvider::default()
        .cipher_suite_provider(CIPHERSUITE)
        .ok_or(anyhow::anyhow!("missing cipher_suite"))
}

/// Signs `payload` with `secret`, the key behind the leaf whose public key is `public`.
pub(crate) async fn sign(
    secret: &SignatureSecretKey,
    public: &SignaturePublicKey,
    payload: &[u8],
) -> anyhow::Result<DeviceProof> {
    anyhow::ensure!(has_prefix(payload), "device proof payload must start with the device proof prefix");
    let signature = cipher_suite()?.sign(secret, payload).await?;
    Ok(DeviceProof { credential: public.to_vec(), signature })
}

/// The leaf key of `username` that `credential` names among `members`, if its Firefly credential
/// is still live at `now`.
pub(crate) fn member_key(
    members: impl IntoIterator<Item = Member>,
    username: &str,
    credential: &[u8],
    now: u64,
) -> Option<SignaturePublicKey> {
    members
        .into_iter()
        .find(|m| m.signing_identity.signature_key.as_bytes() == credential)
        .filter(|m| does_signing_identity_has_this_username(username, &m.signing_identity))
        .filter(|m| {
            // An unparsable expiry counts as expired: fail closed.
            FireflyCredential::from_signing_identity(&m.signing_identity)
                .ok()
                .and_then(|c| c.valid_until_secs().ok())
                .is_some_and(|valid_until| valid_until > now)
        })
        .map(|m| m.signing_identity.signature_key)
}

pub(crate) async fn verify(public: &SignaturePublicKey, payload: &[u8], signature: &[u8]) -> bool {
    if !has_prefix(payload) {
        return false;
    }
    match cipher_suite() {
        Ok(cs) => cs.verify(public, signature, payload).await.is_ok(),
        Err(_) => false,
    }
}
