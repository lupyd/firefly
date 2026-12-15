#![cfg(all(mls_build_async))]

use crate::client::FireflyClient;
use crate::client::{FireflyClientMlsConfig, load_client};
use crate::config::{
    CIPHERSUITE, FireflyCredential, FireflyError, FireflyIdentityProvider, UpdateChannelProposal,
    UpdateRoleInChannelProposal, UpdateRoleProposal, UpdateUserProposal,
};
use crate::extension::{FireflyGroupExtension, FireflyGroupExtensionWrapper};
use crate::rules::{
    does_signing_identity_has_this_username, get_auth_token_from_signing_identity,
    get_username_from_signing_identity,
};
use crate::storage_provider::{
    FfiGroupStateStorage, FfiKeyPackageStorage, FfiPreSharedKeyStorage, MlsGroupStateStorage,
    MlsKeyPackageStorage, MlsPreSharedKeyStorage,
};
use crate::utils::HTTP_CLIENT;
use anyhow::Context;
use firefly_protos::firefly::{
    GroupCommitAndWelcome, GroupKeyPackage, GroupKeyPackages, GroupMessage,
};
use firefly_protos::{self as protos, firefly};
use firefly_protos::{deserialize_proto, serialize_proto};
use mls_rs::group::CommitOutput;
use mls_rs::identity::{Credential, CustomCredential, MlsCredential, SigningIdentity};
use mls_rs::{
    CipherSuiteProvider, CryptoProvider, ExtensionList, Group, MlsMessage,
    crypto::{SignaturePublicKey, SignatureSecretKey},
    extension::MlsExtension,
    group::proposal::MlsCustomProposal,
};
use mls_rs_codec::MlsDecode;
use std::sync::Arc;

pub mod client;
pub mod config;
pub mod device_proof;
pub mod extension;
pub mod jwk;
pub mod rules;
pub mod server;
pub mod sorted_search;
pub mod storage_provider;
pub mod utils;

pub use device_proof::{DEVICE_PROOF_PREFIX, DeviceProof};

#[derive(Debug)]
pub struct EncryptedMessage {
    pub sender: String,
    pub message: Vec<u8>,
}

#[derive(Debug)]
pub enum FireflyMlsReceivedMessage {
    Message(EncryptedMessage),
    Commit,
    Proposal,
    GroupInfo,
    Welcome,
    KeyPackage,
}

pub struct FireflyMlsClient {
    client: FireflyClient,
    identity: Arc<FireflyIdentity>,
    base_url: Arc<str>,
    auth_token_callbacks: Arc<dyn FireflyAuthTokenCallback>,
}

#[derive(Clone)]
pub struct FireflyIdentity {
    secret: SignatureSecretKey,
    public: SignaturePublicKey,
    credential: Vec<u8>,
}

impl FireflyIdentity {
    pub async fn generate(
        token: String,
        base_url: Arc<str>,
        device_id: u8,
        address_id: u64,
    ) -> anyhow::Result<Self> {
        let crypto_provider = mls_rs_crypto_rustcrypto::RustCryptoProvider::default();

        let cipher_suite = crypto_provider
            .cipher_suite_provider(CIPHERSUITE)
            .ok_or(anyhow::anyhow!("missing cipher_suite"))?;
        let (secret, public) = cipher_suite.signature_key_generate().await?;
        let credential = FireflyIdentityProvider::new(base_url)
            .get_credential(public.to_vec(), token, device_id, address_id)
            .await?;

        Ok(Self {
            credential,
            secret,
            public,
        })
    }

    pub async fn refresh(
        &self,
        token: String,
        base_url: Arc<str>,
        device_id: u8,
        address_id: u64,
    ) -> anyhow::Result<Self> {
        let credential = FireflyIdentityProvider::new(base_url)
            .get_credential(self.public.to_vec(), token, device_id, address_id)
            .await?;

        Ok(Self {
            credential: credential,
            secret: self.secret.clone(),
            public: self.public.clone(),
        })
    }

    pub fn to_vec(&self) -> anyhow::Result<Vec<u8>> {
        let s = protos::firefly::FireflyIdentity {
            secret: self.secret.as_bytes().into(),
            public: self.public.as_bytes().into(),
            credential: (&self.credential).into(),
        };
        Ok(serialize_proto(&s)?.to_vec())
    }

    pub fn from_vec(v: Vec<u8>) -> anyhow::Result<Self> {
        let s: protos::firefly::FireflyIdentity = deserialize_proto(&v)?;
        Ok(Self {
            secret: s.secret.to_vec().into(),
            public: s.public.to_vec().into(),
            credential: s.credential.to_vec(),
        })
    }

    /// The (address id, device id) the server signed into this identity's credential.
    pub fn registered_as(&self) -> anyhow::Result<(u64, u8)> {
        let signed: protos::firefly::SignedToken = deserialize_proto(&self.credential)?;
        let token: protos::firefly::AuthToken = deserialize_proto(&signed.payload)?;
        Ok((token.address_id, u8::try_from(token.device_id)?))
    }

    pub fn is_valid_until_secs(&self) -> anyhow::Result<u64> {
        // TODO: make this efficient
        Ok(FireflyCredential::new(self.credential.clone())?.valid_until_secs()?)
    }

    #[inline(always)]
    pub const fn secret(&self) -> &SignatureSecretKey {
        &self.secret
    }

    pub fn signing_identity(&self) -> SigningIdentity {
        let credential = Credential::Custom(CustomCredential::new(
            FireflyCredential::credential_type(),
            self.credential.clone(),
        ));
        let signature_key = self.public.clone();
        SigningIdentity::new(credential, signature_key)
    }
}

impl FireflyMlsClient {
    pub fn get_identity(&self) -> Arc<FireflyIdentity> {
        self.identity.clone()
    }

    pub fn load(
        base_url: String,
        identity: Arc<FireflyIdentity>,
        key_package_repo: Arc<dyn MlsKeyPackageStorage>,
        group_state_storage: Arc<dyn MlsGroupStateStorage>,
        psk_store: Arc<dyn MlsPreSharedKeyStorage>,
        auth_token_callbacks: Arc<dyn FireflyAuthTokenCallback>,
    ) -> anyhow::Result<Self> {
        let base_url: Arc<str> = base_url.into();
        let f = Self {
            client: load_client(
                FireflyIdentity::clone(&identity),
                FfiKeyPackageStorage::new(key_package_repo),
                FfiGroupStateStorage::new(group_state_storage),
                FfiPreSharedKeyStorage::new(psk_store),
                FireflyIdentityProvider::new(base_url.clone()),
            )?,
            identity,
            base_url: base_url.clone(),
            auth_token_callbacks,
        };

        Ok(f)
    }

    pub fn username(&self) -> Option<String> {
        Some(get_username_from_signing_identity(self.client.signing_identity().ok()?.0).ok()?)
    }

    pub async fn create_group(
        &self,
        extension: protos::firefly::FireflyGroupExtension<'_>,
    ) -> anyhow::Result<FireflyMlsGroup> {
        self.create_group_with_settings(extension, String::new(), 0).await
    }

    pub async fn create_group_with_settings(
        &self,
        extension: protos::firefly::FireflyGroupExtension<'_>,
        description: String,
        settings: u32,
    ) -> anyhow::Result<FireflyMlsGroup> {
        self.create_group_in(extension, description, settings, None).await
    }

    /// Creates a group; with `private_channel_of` (parent group id, channel id) the group behind
    /// a private channel of that parent. The server takes a private channel's settings from its
    /// parent and creates one only for the parent's owner.
    pub async fn create_group_in(
        &self,
        extension: protos::firefly::FireflyGroupExtension<'_>,
        description: String,
        settings: u32,
        private_channel_of: Option<(u64, u32)>,
    ) -> anyhow::Result<FireflyMlsGroup> {
        let group_name = extension.name.clone();
        let mut extensions = ExtensionList::new();
        extensions.set(
            FireflyGroupExtension::new(FireflyGroupExtensionWrapper::new(extension))?
                .into_extension()?,
        );
        let mut group = self
            .client
            .create_group(extensions, Default::default(), None)
            .await?;

        let group_info_message = group.group_info_message(true).await?.to_bytes()?;

        let url = format!("{}/group", self.base_url);
        let token = self.auth_token_callbacks.token().await?;

        let body = firefly::Group {
            name: group_name,
            description: description.into(),
            settings,
            state: group_info_message.into(),
            parent_group_id: private_channel_of.map(|(parent, _)| parent).unwrap_or(0),
            parent_channel_id: private_channel_of.map(|(_, channel)| channel).unwrap_or(0),
            ..Default::default()
        };

        let response = HTTP_CLIENT
            .post(url)
            .bearer_auth(token)
            .body(serialize_proto(&body)?)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status code [{}]: {}",
                response.status(),
                response.text().await?
            ));
        }

        let response_body = response.bytes().await?;

        let group_body = deserialize_proto::<firefly::Group>(&response_body)?;

        group.write_to_storage().await?;

        Ok(FireflyMlsGroup::new(
            group_body.id,
            group,
            self.base_url.clone(),
            self.auth_token_callbacks.clone(),
        ))
    }

    pub async fn generate_key_package(&self) -> anyhow::Result<Vec<u8>> {
        // Valid from an hour ago: whoever adds us checks the lifetime against their own clock,
        // so a device whose clock runs ahead would otherwise publish packages nobody can use yet.
        let not_before = crate::utils::get_current_timestamp_in_secs().saturating_sub(60 * 60);
        let package = self
            .client
            .generate_key_package_message(Default::default(), Default::default(), Some(not_before.into()))
            .await?;

        Ok(package.to_bytes()?)
    }

    /// When the lifetime of the key package `message` ends (unix seconds); whoever adds this
    /// device with it after that fails.
    pub fn key_package_lifetime_ends_at(message: &[u8]) -> anyhow::Result<u64> {
        let message = MlsMessage::from_bytes(message)?;
        let key_package = message.as_key_package().context("not a key package")?;
        Ok(key_package.expiration()?.seconds_since_epoch())
    }

    pub fn key_package_info_credential(message: &[u8]) -> anyhow::Result<FireflyCredential> {
        let message = MlsMessage::from_bytes(message)?;
        let key_package = message.as_key_package().context("not a key package")?;

        FireflyCredential::from_signing_identity(key_package.signing_identity())
    }

    pub async fn key_package_reference(message: &[u8]) -> anyhow::Result<Vec<u8>> {
        let message = MlsMessage::from_bytes(message)?;
        let key_package = message.as_key_package().context("not a key package")?;
        let crypto_provider = mls_rs_crypto_rustcrypto::RustCryptoProvider::default();
        let cipher_suite = crypto_provider
            .cipher_suite_provider(CIPHERSUITE)
            .ok_or(anyhow::anyhow!("missing cipher_suite"))?;
        let reference = key_package.to_reference(&cipher_suite).await?;
        Ok(reference.to_vec())
    }

    pub async fn join_group(
        &self,
        group_id: u64,
        welcome_message: Vec<u8>,
    ) -> anyhow::Result<FireflyMlsGroup> {
        Ok(self.join_group_with_adder(group_id, welcome_message).await?.0)
    }

    /// Like [`Self::join_group`], also returning the username of the member whose commit added
    /// this device (the signer of the Welcome's GroupInfo), or None when it can't be read.
    pub async fn join_group_with_adder(
        &self,
        group_id: u64,
        welcome_message: Vec<u8>,
    ) -> anyhow::Result<(FireflyMlsGroup, Option<String>)> {
        let welcome_message: MlsMessage = MlsMessage::mls_decode(&mut welcome_message.as_slice())?;

        let (group, info) = self.client.join_group(None, &welcome_message, None).await?;
        let adder = group
            .member_at_index(info.sender)
            .and_then(|member| get_username_from_signing_identity(&member.signing_identity).ok());
        // the Welcome is the only point a group context is taken without our MlsRules vetting it
        let extension = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .context("no firefly extension on group")?;
        if !extension.deserialize()?.is_valid() {
            return Err(anyhow::anyhow!("welcome carries an invalid firefly group extension"));
        }
        Ok((
            FireflyMlsGroup::new(group_id, group, self.base_url.clone(), self.auth_token_callbacks.clone()),
            adder,
        ))
    }

    pub async fn load_group(
        &self,
        group_id: u64,
        group_identifier: Vec<u8>,
    ) -> anyhow::Result<FireflyMlsGroup> {
        let group = self.client.load_group(&group_identifier).await?;
        Ok(FireflyMlsGroup::new(
            group_id,
            group,
            self.base_url.clone(),
            self.auth_token_callbacks.clone(),
        ))
    }

    pub async fn is_valid_until_secs(&self) -> anyhow::Result<u64> {
        let (identity, _) = self.client.signing_identity()?;
        let credential = FireflyCredential::from_signing_identity(identity)?;
        Ok(credential.valid_until_secs()?)
    }
}

#[async_trait::async_trait]
pub trait FireflyAuthTokenCallback: Send + Sync {
    async fn token(&self) -> anyhow::Result<String>;
}

pub struct FireflyMlsGroup {
    group: tokio::sync::Mutex<Group<FireflyClientMlsConfig>>,
    base_url: Arc<str>,
    auth_token_callback: Arc<dyn FireflyAuthTokenCallback>,
    group_id: u64,
    /// Users whose last device left the group in a commit applied through this object, in
    /// application order. Drained by [`FireflyMlsGroup::take_departures`].
    departures: std::sync::Mutex<Vec<Departure>>,
    /// The earliest epoch whose roster (who holds each leaf) is still the current one, as far as
    /// this object has seen: the epoch it was loaded at, or of the last commit that changed a leaf.
    /// Application messages from then on are attributed correctly (see
    /// [`ensure_application_message_is_current`]).
    roster_unchanged_since: std::sync::atomic::AtomicU64,
}

/// A user whose every device was removed from the group by an MLS-authenticated commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Departure {
    pub username: String,
    /// True only when every device removed in the departing commit had an expired credential
    /// (a stale cleanup). Kicks and voluntary leaves remove at least one live device.
    pub re_addable: bool,
    /// Epoch of the group after the departing commit.
    pub epoch: u64,
}

/// One leaf of the roster before a commit: the owner's username and whether its credential had
/// expired when the commit was processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterLeaf {
    pub username: String,
    pub expired: bool,
}

/// Classifies the users who left the group between two rosters. A user present in `before`
/// with no leaf in `after` departed; the departure is re-addable only if every one of their
/// `before` leaves (all of which were removed) had an expired credential.
pub fn compute_departures<'a>(
    before: &[RosterLeaf],
    after: impl IntoIterator<Item = &'a str>,
    epoch: u64,
) -> Vec<Departure> {
    let after: std::collections::HashSet<&str> = after.into_iter().collect();
    let mut departed: Vec<Departure> = Vec::new();
    for leaf in before {
        if after.contains(leaf.username.as_str()) {
            continue;
        }
        match departed.iter_mut().find(|d| d.username == leaf.username) {
            Some(d) => d.re_addable &= leaf.expired,
            None => departed.push(Departure {
                username: leaf.username.clone(),
                re_addable: leaf.expired,
                epoch,
            }),
        }
    }
    departed
}

/// `now`: the time expiry is judged at (the commit's server time when known).
fn roster_leaves(group: &Group<FireflyClientMlsConfig>, now: u64) -> Vec<RosterLeaf> {
    group
        .roster()
        .members_iter()
        .filter_map(|m| {
            let username = get_username_from_signing_identity(&m.signing_identity).ok()?;
            // An unparsable expiry counts as live: fail closed (not re-addable).
            let expired = FireflyCredential::from_signing_identity(&m.signing_identity)
                .ok()
                .and_then(|c| c.valid_until_secs().ok())
                .map(|valid_until| valid_until <= now)
                .unwrap_or(false);
            Some(RosterLeaf { username, expired })
        })
        .collect()
}

/// The roster before a commit: its leaves for departures, and who holds each leaf.
struct RosterBefore {
    leaves: Vec<RosterLeaf>,
    holders: Vec<(u32, SigningIdentity)>,
}

fn roster_holders(group: &Group<FireflyClientMlsConfig>) -> Vec<(u32, SigningIdentity)> {
    group
        .roster()
        .members_iter()
        .map(|m| (m.index, m.signing_identity))
        .collect()
}

fn roster_before(group: &Group<FireflyClientMlsConfig>) -> RosterBefore {
    roster_before_at(group, crate::utils::get_current_timestamp_in_secs())
}

fn roster_before_at(group: &Group<FireflyClientMlsConfig>, now: u64) -> RosterBefore {
    RosterBefore { leaves: roster_leaves(group, now), holders: roster_holders(group) }
}

fn roster_usernames(group: &Group<FireflyClientMlsConfig>) -> Vec<String> {
    group
        .roster()
        .members_iter()
        .filter_map(|m| get_username_from_signing_identity(&m.signing_identity).ok())
        .collect()
}

impl FireflyMlsGroup {
    pub async fn epoch(&self) -> u64 {
        let group = self.group.lock().await;
        group.context().epoch()
    }

    pub async fn export_secret(
        &self,
        label: &str,
        context: &[u8],
        key_length: usize,
    ) -> anyhow::Result<Vec<u8>> {
        let group = self.group.lock().await;
        let secret = group
            .export_secret(label.as_bytes(), context, key_length)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        Ok(secret.as_bytes().to_vec())
    }

    pub fn new(
        group_id: u64,
        group: Group<FireflyClientMlsConfig>,
        base_url: Arc<str>,
        auth_token_callback: Arc<dyn FireflyAuthTokenCallback>,
    ) -> Self {
        let epoch = group.current_epoch();
        Self {
            group: tokio::sync::Mutex::new(group),
            base_url,
            auth_token_callback,
            group_id,
            departures: Default::default(),
            roster_unchanged_since: std::sync::atomic::AtomicU64::new(epoch),
        }
    }

    /// Drains the departures recorded by commits applied since the last call.
    pub fn take_departures(&self) -> Vec<Departure> {
        std::mem::take(&mut *self.departures.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Whether `username` currently has at least one device in the group's roster.
    pub async fn has_member_user(&self, username: &str) -> bool {
        let group = self.group.lock().await;
        group
            .roster()
            .members_iter()
            .any(|m| does_signing_identity_has_this_username(username, &m.signing_identity))
    }

    fn record_departures(&self, before: &RosterBefore, group: &Group<FireflyClientMlsConfig>) {
        if before.holders != roster_holders(group) {
            self.roster_unchanged_since
                .store(group.current_epoch(), std::sync::atomic::Ordering::Relaxed);
        }
        let after = roster_usernames(group);
        let departures = compute_departures(
            &before.leaves,
            after.iter().map(String::as_str),
            group.current_epoch(),
        );
        if !departures.is_empty() {
            log::info!("group {} departures: {:?}", self.group_id, departures);
            self.departures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(departures);
        }
    }
}

pub struct CommitAndWelcomeMessage {
    pub commit_message: Vec<u8>,
    pub welcome_message: Vec<u8>,
}

impl FireflyMlsGroup {
    pub async fn state(&self) -> anyhow::Result<Vec<u8>> {
        let msg = self.group.lock().await.group_info_message(true).await?;
        let body = msg.to_bytes()?;
        Ok(body)
    }

    pub async fn extension(&self) -> anyhow::Result<Vec<u8>> {
        let group = self.group.lock().await;
        let extension = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .ok_or(anyhow::anyhow!("no firefly extension on group"))?;

        let mut wrapper = extension.deserialize()?;

        for member in group.roster().members() {
            let token = get_auth_token_from_signing_identity(&member.signing_identity)?;

            if wrapper.has_member(&token.username) {
                continue;
            } else {
                wrapper.update_member_even_if_default_role(protos::firefly::FireflyGroupMember {
                    username: token.username.into(),
                    role: 0,
                });
            }
        }

        let result = wrapper.serialize()?;

        Ok(result)
    }

    pub async fn save(&self) -> anyhow::Result<()> {
        Ok(self.group.lock().await.write_to_storage().await?)
    }

    pub async fn encrypt(&self, data: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut group = self.group.lock().await;
        let extension = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .context("no firefly extension on group")?;
        let username = get_username_from_signing_identity(
            &group
                .member_at_index(group.current_member_index())
                .context("local MLS member missing")?
                .signing_identity,
        )?;
        rules::FireflyMlsRules::check_message_sender(&extension.deserialize()?, &username, data)?;
        Ok(group
            .encrypt_application_message(data, Vec::new())
            .await?
            .to_bytes()?)
    }

    /// Check current read access, including for plaintext cached in local storage.
    pub async fn can_see_message(&self, channel_id: u32) -> anyhow::Result<bool> {
        let group = self.group.lock().await;
        let extension = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .context("no firefly extension on group")?;
        let username = get_username_from_signing_identity(
            &group
                .member_at_index(group.current_member_index())
                .context("local MLS member missing")?
                .signing_identity,
        )?;
        Ok(rules::FireflyMlsRules::require_message_permission(
            &extension.deserialize()?,
            &username,
            channel_id,
            config::UserPermission::SeeMessage,
        )
        .is_ok())
    }

    pub async fn has_full_channel_access(&self) -> anyhow::Result<bool> {
        let group = self.group.lock().await;
        let extension = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .context("no firefly extension on group")?;
        let wrapper = extension.deserialize()?;
        let username = get_username_from_signing_identity(
            &group
                .member_at_index(group.current_member_index())
                .context("local MLS member missing")?
                .signing_identity,
        )?;
        let role = wrapper.get_role_of_user(&username).unwrap_or(0);
        if role == 1 {
            return Ok(true);
        }
        if !rules::has_permission(
            rules::FireflyMlsRules::message_permissions(&wrapper, &username, 0),
            config::UserPermission::SeeMessage as u32,
        ) {
            return Ok(false);
        }
        for ch in &wrapper.inner().channels {
            if !rules::has_permission(
                rules::FireflyMlsRules::message_permissions(&wrapper, &username, ch.id),
                config::UserPermission::SeeMessage as u32,
            ) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether `username` may pin messages in every channel (the owner always may): only such a
    /// member's pin snapshot capability is applied by a device that is not being handed history.
    pub async fn can_pin_everywhere(&self, username: &str) -> anyhow::Result<bool> {
        let group = self.group.lock().await;
        let extension = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .context("no firefly extension on group")?;
        let wrapper = extension.deserialize()?;
        if wrapper.get_role_of_user(username).unwrap_or(0) == 1 {
            return Ok(true);
        }
        let pin = config::UserPermission::PinMessage as u32;
        Ok(rules::has_permission(rules::FireflyMlsRules::message_permissions(&wrapper, username, 0), pin)
            && wrapper
                .inner()
                .channels
                .iter()
                .all(|ch| rules::has_permission(rules::FireflyMlsRules::message_permissions(&wrapper, username, ch.id), pin)))
    }

    pub async fn is_owner(&self) -> anyhow::Result<bool> {
        let group = self.group.lock().await;
        let extension = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .context("no firefly extension on group")?;
        let wrapper = extension.deserialize()?;
        let username = get_username_from_signing_identity(
            &group
                .member_at_index(group.current_member_index())
                .context("local MLS member missing")?
                .signing_identity,
        )?;
        Ok(wrapper.get_role_of_user(&username).unwrap_or(0) == 1)
    }

    pub async fn process(&self, message: &[u8]) -> anyhow::Result<FireflyMlsReceivedMessage> {
        self.process_at(message, None).await
    }

    /// Processes a message the server delivered with the given server time (unix seconds; for
    /// group messages, `utils::server_id_time_secs` of its id). A commit is then validated as of
    /// that time, not this device's clock: credential expiry is a property of when the server
    /// accepted the commit, and every member must reach the same verdict on it however late it
    /// processes it (see `utils::with_commit_time`).
    pub async fn process_at(
        &self,
        message: &[u8],
        server_time_secs: Option<u64>,
    ) -> anyhow::Result<FireflyMlsReceivedMessage> {
        let mut group = self.group.lock().await;

        let message = MlsMessage::from_bytes(message)?;
        ensure_application_message_is_current(
            &message,
            group.current_epoch(),
            self.roster_unchanged_since.load(std::sync::atomic::Ordering::Relaxed),
        )?;

        let before = (!is_application_message(&message)).then(|| {
            roster_before_at(
                &group,
                server_time_secs.unwrap_or_else(crate::utils::get_current_timestamp_in_secs),
            )
        });
        let msg = crate::utils::with_commit_time(
            server_time_secs,
            group.process_incoming_message(message),
        )
        .await?;
        if let (Some(before), mls_rs::group::ReceivedMessage::Commit(_)) = (&before, &msg) {
            self.record_departures(before, &group);
        }
        let out = match msg {
            mls_rs::group::ReceivedMessage::ApplicationMessage(application_message_description) => {
                let sender_username = get_username_from_signing_identity(
                    &group
                        .member_at_index(application_message_description.sender_index)
                        .ok_or(anyhow::anyhow!("member at index doesn't exist"))?
                        .signing_identity,
                )?;

                let extension = group
                    .context()
                    .extensions()
                    .get_as::<FireflyGroupExtension>()?
                    .context("no firefly extension on group")?;
                let wrapper = extension.deserialize()?;
                let data = application_message_description.data();
                rules::FireflyMlsRules::check_message_sender(&wrapper, &sender_username, data)?;

                FireflyMlsReceivedMessage::Message(EncryptedMessage {
                    sender: sender_username,
                    message: application_message_description.data().into(),
                })
            }
            mls_rs::group::ReceivedMessage::Commit(_commit_message_description) => {
                FireflyMlsReceivedMessage::Commit
            }
            mls_rs::group::ReceivedMessage::Proposal(_proposal_message_description) => {
                FireflyMlsReceivedMessage::Proposal
            }
            mls_rs::group::ReceivedMessage::GroupInfo(_) => FireflyMlsReceivedMessage::GroupInfo,
            mls_rs::group::ReceivedMessage::Welcome => FireflyMlsReceivedMessage::Welcome,
            mls_rs::group::ReceivedMessage::KeyPackage(_) => FireflyMlsReceivedMessage::KeyPackage,
        };
        Ok(out)
    }

    /// Before adding devices of `username`: if they already have [`rules::MAX_DEVICES_ALLOWED`]
    /// devices in the group, first commit the removal of the inactive ones (expired, or no longer
    /// among the account's devices on the server). The group rules would otherwise evict their
    /// oldest device implicitly, which the server refuses: every member computes that eviction
    /// locally, so it can't be changed without splitting old and new clients.
    async fn make_room_for(&self, username: &str) -> anyhow::Result<()> {
        let (count, mine) = {
            let group = self.group.lock().await;
            let count = rules::get_devices_already_in(&group.roster(), username).len();
            let mine = get_username_from_signing_identity(group.current_member_signing_identity()?)?;
            (count, mine)
        };
        if count < rules::MAX_DEVICES_ALLOWED {
            return Ok(());
        }
        let url = format!("{}/group/keyPackages?other={}&all=true", self.base_url, username);
        let token = self.auth_token_callback.token().await?;
        let response = HTTP_CLIENT.get(url).bearer_auth(&token).send().await?;
        anyhow::ensure!(response.status().is_success(), "unexpected status code: [{}]", response.status());
        let current: Vec<u64> = deserialize_proto::<GroupKeyPackages>(&response.bytes().await?)?
            .packages
            .iter()
            .map(|p| p.address)
            .collect();
        let gone: Vec<u64> = {
            let group = self.group.lock().await;
            rules::get_devices_already_in(&group.roster(), username)
                .iter()
                .map(|(_, t)| t.address_id)
                .filter(|address| !current.contains(address))
                .collect()
        };
        log::info!("{username} is at the device limit in this group; removing inactive devices {gone:?} first");
        self.remove_gone_devices(&mine, &gone).await?;
        let group = self.group.lock().await;
        anyhow::ensure!(
            rules::get_devices_already_in(&group.roster(), username).len() < rules::MAX_DEVICES_ALLOWED,
            "{username} already has {} active devices in this group",
            rules::MAX_DEVICES_ALLOWED
        );
        Ok(())
    }

    pub async fn re_add_member(&self, username: String, address_id: u64) -> anyhow::Result<u64> {
        let url = format!(
            "{}/group/keyPackages?other={}&address={}",
            self.base_url, username, address_id
        );

        let token = self.auth_token_callback.token().await?;

        let response = HTTP_CLIENT.get(url).bearer_auth(&token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status code: [{}]: {}",
                response.status(),
                response.text().await?
            ));
        }

        let body = response.bytes().await?;
        let package = deserialize_proto::<GroupKeyPackage>(&body)?;
        let key_package = MlsMessage::from_bytes(&package.package)?;
        if package.address != address_id {
            return Err(anyhow::anyhow!(
                "server returned key package for address {} instead of {}",
                package.address,
                address_id
            ));
        }
        ensure_key_package_belongs_to(&key_package, &username, address_id)?;

        // At the device limit an in-place re-add is an Add for a user with every device slot
        // taken, which the server refuses: take the device's old leaf out first.
        let to_clear = {
            let group = self.group.lock().await;
            re_add_leaf_to_clear(&group.roster(), &username, address_id)
        };
        if let Some(leaf) = to_clear {
            let mut group = self.group.lock().await;
            log::info!("{username} is at the device limit; removing the leaf of {address_id} before re-adding it");
            let commit = group.commit_builder().remove_member(leaf)?.build().await?;
            self.send_commit_to_server_and_apply_commit(&mut group, commit).await?;
        }
        self.make_room_for(&username).await?;

        let mut group = self.group.lock().await;

        let mut commit_builder = group.commit_builder();

        let mut invitee_addresses = Vec::new();

        commit_builder = commit_builder.add_member(key_package)?;

        invitee_addresses.push(package.address);

        let commit = commit_builder.build().await?;

        match self
            .send_commit_and_welcome_to_server(commit, &username, invitee_addresses)
            .await
        {
            Ok(id) => {
                let before = roster_before(&group);
                group.apply_pending_commit().await?;
                self.record_departures(&before, &group);

                group.write_to_storage().await?;

                return Ok(id);
            }

            Err(err) => {
                group.clear_pending_commit();

                return Err(err);
            }
        };
    }

    pub async fn add_member(&self, username: String, role_id: u32) -> anyhow::Result<u64> {
        self.add_devices_of(username, Some(role_id)).await
    }

    /// Adds the other devices of this member's own account (`username`) that aren't in the group
    /// yet, e.g. right after creating it: the creating device is its only member then. Leaves
    /// roles alone. Returns the commit id, or 0 when there was no device to add.
    pub async fn add_own_devices(&self, username: String) -> anyhow::Result<u64> {
        self.add_devices_of(username, None).await
    }

    /// Adds every device of `username` not in the group yet, from their key packages; with a
    /// role, as a new member with that role.
    async fn add_devices_of(&self, username: String, role_id: Option<u32>) -> anyhow::Result<u64> {
        self.make_room_for(&username).await?;
        let url = format!(
            "{}/group/keyPackages?other={}&all=true",
            self.base_url, username
        );

        let token = self.auth_token_callback.token().await?;

        let response = HTTP_CLIENT.get(url).bearer_auth(&token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status code: [{}]: {}",
                response.status(),
                response.text().await?
            ));
        }

        let body = response.bytes().await?;

        let packages = deserialize_proto::<GroupKeyPackages>(&body)?;

        if packages.packages.is_empty() {
            if role_id.is_none() {
                return Ok(0);
            }
            return Err(anyhow::anyhow!("No key packages found"));
        }

        let mut group = self.group.lock().await;

        let current_addresses: Vec<u64> = group
            .roster()
            .members_iter()
            .filter_map(|m| {
                crate::rules::get_auth_token_from_signing_identity(&m.signing_identity)
                    .ok()
                    .map(|t| t.address_id)
            })
            .collect();

        let mut last_expired_err = None;
        let mut valid_packages = Vec::new();

        for package in packages.packages {
            if current_addresses.contains(&package.address) {
                log::info!("Skip adding member {}, already in group", package.address);
                continue;
            }

            if let Err(err) = MlsMessage::from_bytes(&package.package)
                .map_err(anyhow::Error::from)
                .and_then(|m| ensure_key_package_belongs_to(&m, &username, package.address))
            {
                log::warn!(
                    "Skipping key package for address {} of user {}: {}",
                    package.address, username, err
                );
                continue;
            }

            if let Ok(message) = MlsMessage::from_bytes(&package.package) {
                if let Some(kp) = message.as_key_package() {
                    if let Ok(cred) = crate::config::FireflyCredential::from_signing_identity(kp.signing_identity()) {
                        if !*crate::utils::EMULATOR_MODE && cred.is_expired().is_some() {
                            let valid_until = cred.valid_until_secs().unwrap_or_default();
                            let now = crate::utils::get_current_timestamp_in_secs();
                            log::warn!(
                                "Skipping stale device address {} for user {}: token expired valid_until {}: now {}",
                                package.address, username, valid_until, now
                            );
                            last_expired_err = Some(anyhow::anyhow!(
                                "token expired valid_until {}: now {}",
                                valid_until, now
                            ));
                            continue;
                        }
                    }
                }
            }
            valid_packages.push(package);
        }

        if valid_packages.is_empty() {
            if let Some(err) = last_expired_err.filter(|_| role_id.is_some()) {
                return Err(err);
            }
            log::info!("No new members to add, skipping commit");
            return Ok(0);
        }

        let mut commit_builder = group.commit_builder();
        let mut invitee_addresses = Vec::new();

        for package in valid_packages {
            commit_builder =
                commit_builder.add_member(MlsMessage::from_bytes(&package.package)?)?;

            invitee_addresses.push(package.address);
        }

        if let Some(role_id) = role_id {
            commit_builder = commit_builder.custom_proposal(
                UpdateUserProposal {
                    username: username.clone(),
                    role_id,
                }
                .to_custom_proposal()?,
            );
        }

        let commit = commit_builder.build().await?;

        match self
            .send_commit_and_welcome_to_server(commit, &username, invitee_addresses)
            .await
        {
            Ok(id) => {
                let before = roster_before(&group);
                group.apply_pending_commit().await?;
                self.record_departures(&before, &group);
                group.write_to_storage().await?;

                return Ok(id);
            }
            Err(err) => {
                group.clear_pending_commit();
                return Err(err);
            }
        };
    }

    /// `(address_id, device_id, username)` of the other members' leaves (not this device's),
    /// taken from the auth token in each leaf credential. Leaves without an address are skipped.
    pub async fn member_device_addresses(&self) -> Vec<(u64, u32, String)> {
        let group = self.group.lock().await;
        let mine = group.current_member_index();
        group
            .roster()
            .members_iter()
            .filter(|m| m.index != mine)
            .filter_map(|m| get_auth_token_from_signing_identity(&m.signing_identity).ok())
            .filter(|t| t.address_id != 0)
            .map(|t| (t.address_id, t.device_id, t.username.into_owned()))
            .collect()
    }

    /// Removes the leaves of the given device addresses that this member may remove without the
    /// ManageMember permission (see `rules`): devices of its own user, devices whose credential
    /// expired, and devices older than their user's newest one. Returns the commit id, or `None`
    /// when there was nothing it may remove.
    pub async fn remove_gone_devices(&self, my_username: &str, gone: &[u64]) -> anyhow::Result<Option<u64>> {
        let mut group = self.group.lock().await;
        let mine = group.current_member_index();
        // Receivers check the expiry against their own clock, so only count a credential as
        // expired once it is an hour past, leaving room for clock skew between devices.
        const EXPIRY_MARGIN_SECS: u64 = 60 * 60;
        let now = crate::utils::get_current_timestamp_in_secs();
        let tokens: Vec<_> = group
            .roster()
            .members_iter()
            .filter_map(|m| get_auth_token_from_signing_identity(&m.signing_identity).ok().map(|t| (m.index, t)))
            .collect();
        let newest = |username: &str| {
            tokens
                .iter()
                .filter(|(_, t)| t.username == username)
                .map(|(_, t)| t.valid_until)
                .max()
                .unwrap_or(0)
        };
        let candidates: Vec<u32> = tokens
            .iter()
            .filter(|(index, t)| {
                let expired = t.valid_until.saturating_add(EXPIRY_MARGIN_SECS) < now;
                // A member whose credential expired (a device that stayed away past it without
                // renewing) blocks everyone who joins after it: joiners check every member's
                // credential. Removing it records a stale departure, so it is re-added when it
                // comes back with a renewed one.
                *index != mine
                    && (expired
                        || (gone.contains(&t.address_id)
                            && (t.username == my_username || t.valid_until < newest(&t.username))))
            })
            .map(|(index, _)| *index)
            .collect();
        let indices = removable_under_strict_rules(&group, my_username, candidates, now)?;
        if indices.is_empty() {
            return Ok(None);
        }
        let mut builder = group.commit_builder();
        for index in indices {
            builder = builder.remove_member(index)?;
        }
        let commit = builder.build().await?;
        self.send_commit_to_server_and_apply_commit(&mut *group, commit).await.map(Some)
    }

    /// The address of this device's own leaf, from its credential.
    pub async fn own_address_id(&self) -> anyhow::Result<u64> {
        let group = self.group.lock().await;
        Ok(get_auth_token_from_signing_identity(group.current_member_signing_identity()?)?.address_id)
    }

    pub async fn kick_member(&self, username: &str) -> anyhow::Result<u64> {
        let mut indices = Vec::new();

        let mut group = self.group.lock().await;
        for member in group.roster().members_iter() {
            if does_signing_identity_has_this_username(username, &member.signing_identity) {
                indices.push(member.index);
            }
        }

        if indices.is_empty() {
            return Err(anyhow::anyhow!("user does not exist"));
        }

        let mut builder = group.commit_builder();

        for index in indices {
            builder = builder.remove_member(index)?;
        }

        let commit = builder.build().await?;

        self.send_commit_to_server_and_apply_commit(&mut *group, commit)
            .await
    }

    pub async fn update_channel(
        &self,
        id: u32,
        delete: bool,
        name: String,
        channel_ty: u8,
        default_permissions: u32,
    ) -> anyhow::Result<u64> {
        self.commit_custom_proposals(std::iter::once(UpdateChannelProposal {
            delete,
            id,
            name,
            channel_ty,
            default_permissions,
        }))
        .await
    }

    async fn commit_custom_proposals<I, C>(&self, proposals: I) -> anyhow::Result<u64>
    where
        I: Iterator<Item = C>,
        C: MlsCustomProposal,
    {
        let mut group = self.group.lock().await;
        let mut commit_builder = group.commit_builder();
        for proposal in proposals {
            commit_builder = commit_builder.custom_proposal(proposal.to_custom_proposal()?);
        }

        let commit = commit_builder.build().await?;

        self.send_commit_to_server_and_apply_commit(&mut *group, commit)
            .await
    }

    pub async fn update_roles(
        &self,
        proposals: impl Iterator<Item = UpdateRoleProposal>,
    ) -> anyhow::Result<u64> {
        self.commit_custom_proposals(proposals).await
    }

    pub async fn update_roles_in_channel(
        &self,
        proposals: impl Iterator<Item = UpdateRoleInChannelProposal>,
    ) -> anyhow::Result<u64> {
        self.commit_custom_proposals(proposals).await
    }

    pub async fn update_users(
        &self,
        proposals: impl Iterator<Item = UpdateUserProposal>,
    ) -> anyhow::Result<u64> {
        // Role 0 (back to the default role) was never applied by the group rules, and changing
        // how every member applies it would split old and new clients. Resetting is done by the
        // owner instead, with the group extension carried in the commit (applied the same by
        // every version).
        let (resets, updates): (Vec<_>, Vec<_>) = proposals.partition(|p| p.role_id == 0);
        let mut last = 0;
        if !resets.is_empty() {
            last = self.reset_roles_to_default(resets.iter().map(|p| p.username.to_string())).await?;
        }
        if !updates.is_empty() {
            last = self.commit_custom_proposals(updates.into_iter()).await?;
        }
        Ok(last)
    }

    /// Owner only: puts users back on the group's default role by committing the group extension
    /// without their role entries. Owners can't be reset this way. Returns 0 if nobody had a role.
    pub async fn reset_roles_to_default(&self, usernames: impl Iterator<Item = String>) -> anyhow::Result<u64> {
        let mut group = self.group.lock().await;
        let me = get_username_from_signing_identity(group.current_member_signing_identity()?)?;
        let current = group
            .context()
            .extensions()
            .get_as::<FireflyGroupExtension>()?
            .context("no firefly extension on group")?;
        let mut extension = current.deserialize()?;
        anyhow::ensure!(
            extension.is_owner(&me),
            "only the group owner can set a member back to the default role"
        );
        let mut changed = false;
        for username in usernames {
            anyhow::ensure!(!extension.is_owner(&username), "the owner's role can't be reset");
            changed |= extension.delete_member(&username).is_some();
        }
        if !changed {
            return Ok(0);
        }
        let mut extensions = group.context().extensions().clone();
        extensions.set_from(FireflyGroupExtension::new(extension)?)?;
        let commit = group.commit_builder().set_group_context_ext(extensions)?.build().await?;
        self.send_commit_to_server_and_apply_commit(&mut *group, commit).await
    }

    /// When the credential in this device's own leaf of the group expires (unix seconds).
    pub async fn own_credential_valid_until(&self) -> anyhow::Result<u64> {
        let group = self.group.lock().await;
        let identity = group.current_member_signing_identity()?;
        Ok(FireflyCredential::from_signing_identity(identity)?.valid_until_secs()?)
    }

    /// Signs a device proof `payload` (it must start with [`DEVICE_PROOF_PREFIX`]) with this
    /// device's MLS signature key, `identity`'s, which must be the key of its leaf in the group.
    pub async fn sign_device_proof(
        &self,
        identity: &FireflyIdentity,
        payload: &[u8],
    ) -> anyhow::Result<DeviceProof> {
        let leaf_key = self.group.lock().await.current_member_signing_identity()?.signature_key.clone();
        anyhow::ensure!(
            leaf_key == identity.public,
            "this device's leaf in group {} has another signature key",
            self.group_id
        );
        device_proof::sign(identity.secret(), &leaf_key, payload).await
    }

    /// Whether `signature` over `payload` (which must start with [`DEVICE_PROOF_PREFIX`]) was made
    /// by the device whose leaf key is `credential`, a leaf of `username` in the current roster
    /// with a live credential.
    pub async fn verify_device_proof(
        &self,
        username: &str,
        credential: &[u8],
        payload: &[u8],
        signature: &[u8],
    ) -> bool {
        let now = crate::utils::get_current_timestamp_in_secs();
        let key = {
            let group = self.group.lock().await;
            device_proof::member_key(group.roster().members_iter(), username, credential, now)
        };
        match key {
            Some(key) => device_proof::verify(&key, payload, signature).await,
            None => false,
        }
    }

    pub async fn update_leaf(&self, identity: &FireflyIdentity) -> anyhow::Result<u64> {
        let mut group = self.group.lock().await;

        let signing_identity = identity.signing_identity();

        let secret = identity.secret().to_owned();
        let commit = group
            .commit_builder()
            .set_new_signing_identity(secret, signing_identity)
            .build()
            .await?;

        self.send_commit_to_server_and_apply_commit(&mut group, commit)
            .await
    }

    pub async fn group_identifier(&self) -> anyhow::Result<Vec<u8>> {
        let group_id = self.group.lock().await.group_id().to_vec();
        Ok(group_id)
    }

    pub fn group_id(&self) -> u64 {
        self.group_id
    }

    async fn send_commit_to_server_and_apply_commit(
        &self,
        group: &mut Group<FireflyClientMlsConfig>,
        commit: CommitOutput,
    ) -> anyhow::Result<u64> {
        log::info!(
            "sending commit to server: group_epoch: {}, commit_epoch: {:?}",
            group.current_epoch(),
            commit.commit_message.epoch(),
        );

        match self.send_commit_to_server(commit).await {
            Ok(id) => {
                log::info!("server accepted commit: msg_id: {}", id);
                log::info!(
                    "has pending_commit: {}, applying pending commit",
                    group.has_pending_commit()
                );

                let before = roster_before(group);
                let desc = group.apply_pending_commit().await?;
                self.record_departures(&before, group);

                log::info!("applied pending commit: {:?}", desc);

                group.write_to_storage().await?;

                return Ok(id);
            }
            Err(err) => {
                log::info!("server rejected commit: {:?}", err);
                group.clear_pending_commit();
                return Err(anyhow::anyhow!(err));
            }
        }
    }

    async fn send_commit_to_server(&self, commit: CommitOutput) -> anyhow::Result<u64> {
        let token = self.auth_token_callback.token().await?;

        let url = format!("{}/group/commit", self.base_url);

        let message = GroupMessage {
            id: 0,
            groupId: self.group_id,
            message: commit.commit_message.to_bytes()?.into(),
            epoch: commit.commit_message.epoch().unwrap_or_default() as u32,
            // Commits carry no application message to hash.
            hashValue: 0,
        };

        let response = HTTP_CLIENT
            .post(url)
            .bearer_auth(token)
            .body(serialize_proto(&message)?)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let response_body = response.bytes().await?;

        let message = deserialize_proto::<GroupMessage>(&response_body)?;

        return Ok(message.id);
    }
    async fn send_commit_and_welcome_to_server(
        &self,
        commit: CommitOutput,
        invitee: &str,
        invitee_ids: Vec<u64>,
    ) -> anyhow::Result<u64> {
        let token = self.auth_token_callback.token().await?;

        let url = format!("{}/group/commitAndWelcome", self.base_url);

        log::info!("welcome messages length: {}", commit.welcome_messages.len());

        if commit.welcome_messages.is_empty() {
            return Err(anyhow::anyhow!(
                "unexpected welcome messages length: {}",
                commit.welcome_messages.len()
            ));
        }

        let welcome_messages: Vec<Vec<u8>> = commit
            .welcome_messages
            .iter()
            .map(|m| m.to_bytes().unwrap())
            .collect();
        let commit_message = commit.commit_message.to_bytes()?;

        let message = GroupCommitAndWelcome {
            groupId: self.group_id,
            commitMessage: commit_message.into(),
            welcomeMessages: welcome_messages.into_iter().map(|v| v.into()).collect(),
            invitee: invitee.into(),
            inviteeAddresses: invitee_ids,
            ..Default::default()
        };

        if commit.welcome_messages.len() > 1 {
            log::info!("sending {} welcome messages", commit.welcome_messages.len());
        }

        let response = HTTP_CLIENT
            .post(url)
            .bearer_auth(token)
            .body(serialize_proto(&message)?)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let response_body = response.bytes().await?;

        let message = deserialize_proto::<GroupMessage>(&response_body)?;

        return Ok(message.id);
    }
}

/// Before re-adding the device `address_id` of `username` in place: the leaf it holds, when
/// `username` has [`rules::MAX_DEVICES_ALLOWED`] devices in the group. An Add for a user at the
/// limit is refused (see [`rules::StrictRules::check_add`]), so that leaf goes in a commit of its
/// own first. None when there is room (the Add replaces the leaf itself) or the device has none.
pub fn re_add_leaf_to_clear(roster: &mls_rs::group::Roster, username: &str, address_id: u64) -> Option<u32> {
    let devices = rules::get_devices_already_in(roster, username);
    if devices.len() < rules::MAX_DEVICES_ALLOWED {
        return None;
    }
    devices
        .iter()
        .find(|(_, token)| token.address_id == address_id)
        .map(|(member, _)| member.index)
}

/// Of `candidates` (leaf indices, oldest first preferred), those this member can remove in one
/// commit under [`rules::StrictRules`], which the server enforces: a commit including any other
/// would be refused as a whole.
fn removable_under_strict_rules(
    group: &Group<FireflyClientMlsConfig>,
    my_username: &str,
    mut candidates: Vec<u32>,
    now: u64,
) -> anyhow::Result<Vec<u32>> {
    let extension = group
        .context()
        .extensions()
        .get_as::<FireflyGroupExtension>()?
        .context("no firefly extension on group")?;
    let extension = extension.deserialize()?;
    let devices = rules::RosterDevice::from_roster(&group.roster());
    let valid_until = |index: u32| {
        devices.iter().find(|d| d.index == index).map(|d| d.valid_until).unwrap_or(0)
    };
    candidates.sort_by_key(|index| valid_until(*index));
    let role = extension.get_role_of_user(my_username).unwrap_or(0);
    let permissions = extension.get_permissions_from_role_id(role).unwrap_or(0);
    let mut chosen: Vec<u32> = Vec::new();
    for candidate in candidates {
        let mut trial = chosen.clone();
        trial.push(candidate);
        let strict = rules::StrictRules::from_parts(&extension, devices.clone(), trial.iter().copied(), now);
        if trial.iter().all(|index| strict.check_remove(my_username, permissions, *index).is_ok()) {
            chosen = trial;
        } else {
            log::info!("leaving leaf {candidate} in the group: the group rules keep it");
        }
    }
    Ok(chosen)
}

/// Whether processing a commit failed for good: the commit is invalid as this member sees it
/// (a credential, a rule, the key schedule), so trying again will fail the same way and the
/// member is stranded at its epoch until it is re-added. Failures to reach the key server or
/// storage are not permanent.
pub fn is_permanent_commit_failure(err: &anyhow::Error) -> bool {
    let Some(mls) = err.chain().find_map(|e| e.downcast_ref::<mls_rs::error::MlsError>()) else {
        return false;
    };
    use mls_rs::error::MlsError;
    match mls {
        MlsError::GroupStorageError(_)
        | MlsError::KeyPackageRepoError(_)
        | MlsError::PskStoreError(_)
        | MlsError::CryptoProviderError(_) => false,
        MlsError::IdentityProviderError(_) => {
            // a JWKS fetch that failed (offline, server down) is retried; anything else is the
            // credential itself
            let text = format!("{err:#}");
            !(text.contains("failed to fetch fresh jwks")
                || text.contains("unexpected status code")
                || text.contains("error sending request"))
        }
        MlsError::InvalidEpoch | MlsError::CantProcessMessageFromSelf => false,
        _ => true,
    }
}

/// Reasons a member's device disputes a commit (`GroupCommitReport.reason`). The server can't
/// check any of these (it holds no epoch secrets), and each is the committer's doing: a bad tag
/// fails for every member alike, a path secret that doesn't decrypt or match only for the members
/// it was encrypted to. 0 means the device applied the commit.
pub const COMMIT_APPLIED: u32 = 0;
pub const COMMIT_DISPUTE_MEMBERSHIP_TAG: u32 = 1;
pub const COMMIT_DISPUTE_CONFIRMATION_TAG: u32 = 2;
pub const COMMIT_DISPUTE_PATH_SECRET: u32 = 3;

/// Whether processing a commit failed for a reason a member disputes (see [`COMMIT_APPLIED`]).
/// Other failures (an identity the device's clock already finds expired, storage, ...) are this
/// device's own and never undo a commit for everyone.
pub fn commit_dispute_reason(err: &anyhow::Error) -> Option<u32> {
    match err.downcast_ref::<mls_rs::error::MlsError>()? {
        mls_rs::error::MlsError::InvalidMembershipTag => Some(COMMIT_DISPUTE_MEMBERSHIP_TAG),
        mls_rs::error::MlsError::InvalidConfirmationTag => Some(COMMIT_DISPUTE_CONFIRMATION_TAG),
        // The path secret encrypted to this member doesn't decrypt (HPKE), or doesn't derive the
        // public keys the commit put in the tree.
        mls_rs::error::MlsError::PubKeyMismatch | mls_rs::error::MlsError::CryptoProviderError(_) => {
            Some(COMMIT_DISPUTE_PATH_SECRET)
        }
        _ => None,
    }
}

/// The epoch a commit was made in (the group's epoch before it), or None for anything else.
pub fn commit_epoch(message: &MlsMessage) -> Option<u64> {
    match message.description() {
        mls_rs::MlsMessageDescription::PublicProtocolMessage {
            epoch_id,
            content_type: mls_rs::group::ContentType::Commit,
            ..
        } => Some(epoch_id),
        _ => None,
    }
}

pub fn is_application_message(message: &MlsMessage) -> bool {
    matches!(
        message.description(),
        mls_rs::MlsMessageDescription::PrivateProtocolMessage {
            content_type: mls_rs::group::ContentType::Application,
            ..
        } | mls_rs::MlsMessageDescription::PublicProtocolMessage {
            content_type: mls_rs::group::ContentType::Application,
            ..
        }
    )
}

/// mls-rs decrypts application messages from retained prior epochs, but senders are resolved
/// and authorised against the current roster and rules. A leaf index can be reused after a
/// kick, so an old-epoch message would be attributed to whoever holds that leaf now: one is
/// accepted only from `roster_unchanged_since` on, while every leaf has had the same holder.
/// That keeps a message sent just before a commit that changed no leaf (a rename, a channel)
/// for the members already past it, the committer above all.
pub fn ensure_application_message_is_current(
    message: &MlsMessage,
    current_epoch: u64,
    roster_unchanged_since: u64,
) -> anyhow::Result<()> {
    if let mls_rs::MlsMessageDescription::PrivateProtocolMessage {
        epoch_id,
        content_type: mls_rs::group::ContentType::Application,
        ..
    } = message.description()
    {
        if epoch_id > current_epoch || epoch_id < roster_unchanged_since.min(current_epoch) {
            return Err(anyhow::anyhow!(
                "rejecting application message from epoch {} in epoch {}",
                epoch_id,
                current_epoch
            ));
        }
    }
    Ok(())
}

/// Key packages are served by the untrusted server; only accept one whose signed credential
/// names the user (and device address) we asked for.
pub fn ensure_key_package_belongs_to(
    message: &MlsMessage,
    username: &str,
    address_id: u64,
) -> anyhow::Result<()> {
    let key_package = message.as_key_package().context("not a key package")?;
    let token = get_auth_token_from_signing_identity(key_package.signing_identity())?;
    if token.username != username {
        return Err(anyhow::anyhow!(
            "key package belongs to {} instead of {}",
            token.username,
            username
        ));
    }
    if token.address_id != address_id {
        return Err(anyhow::anyhow!(
            "key package belongs to address {} instead of {}",
            token.address_id,
            address_id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod registered_as_tests {
    use super::*;

    #[test]
    fn registered_as_reads_the_address_and_device_the_server_signed() {
        let token = protos::firefly::AuthToken { username: "alice".into(), valid_until: 1, address_id: 10447, device_id: 58, ..Default::default() };
        let signed = protos::firefly::SignedToken { kid: "k".into(), payload: serialize_proto(&token).unwrap().to_vec().into(), ..Default::default() };
        let identity = FireflyIdentity {
            secret: vec![1u8; 32].into(),
            public: vec![2u8; 32].into(),
            credential: serialize_proto(&signed).unwrap().to_vec(),
        };
        assert_eq!(identity.registered_as().unwrap(), (10447, 58));
    }
}
