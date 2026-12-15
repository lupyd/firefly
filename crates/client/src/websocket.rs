use crate::callbacks::{CallSignal, GroupMeetingSignal, ReadUserMessagesUpto};
use crate::storage::GroupMessage;
#[path = "group_snapshots.rs"]
mod group_snapshots;
#[path = "own_device_trust.rs"]
mod own_device_trust;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64},
    },
    time::Duration,
};

use anyhow::Context;
use base64::Engine;
use bytes::Bytes;
use firefly_protos::firefly::{self};
use futures::{SinkExt, StreamExt};
use libsignal_protocol::{DeviceId, PreKeyId, ProtocolAddress};
use mls_rs::MlsMessage;
use rand::RngCore;
use crate::sql::SqlitePool;
use tokio::sync::{RwLock, mpsc::Sender, oneshot};
use crate::transport::{Message, WsStream};

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct DangerNoCertVerifier;

#[cfg(not(target_arch = "wasm32"))]
impl rustls::client::danger::ServerCertVerifier for DangerNoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
        ]
    }
}

/// Accepts only end-entity certificates whose SHA-256 digest is pinned, mirroring the browser
/// `serverCertificateHashes` option. Used for self-signed local/test servers.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct PinnedCertVerifier {
    hashes: Vec<[u8; 32]>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

#[cfg(not(target_arch = "wasm32"))]
impl rustls::client::danger::ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use sha2::Digest;
        let digest: [u8; 32] = sha2::Sha256::digest(end_entity.as_ref()).into();
        if self.hashes.iter().any(|h| *h == digest) {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds the rustls config for WebTransport.
///
/// Certificates are verified against the webpki roots. For local and test servers with
/// self-signed certificates either pin them with `FIREFLY_WT_CERT_SHA256` (comma separated hex
/// digests of the DER certificate) or, as a last resort, set `FIREFLY_WT_INSECURE=1`.
/// Test-only overrides for reaching a local server with a self-signed certificate
/// (FIREFLY_WT_CERT_SHA256, FIREFLY_WT_INSECURE, WT_HOST). They are compiled in only with the
/// `test-hooks` feature, so release apps always verify WebTransport certificates against the
/// public roots, whatever the environment says.
#[cfg(all(feature = "test-hooks", not(target_arch = "wasm32")))]
fn test_hook_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

#[cfg(all(not(feature = "test-hooks"), not(target_arch = "wasm32")))]
fn test_hook_env(_name: &str) -> Option<String> {
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn wt_client_crypto() -> anyhow::Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let _ = rustls::crypto::ring::default_provider().install_default();

    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?;

    let pinned: Vec<[u8; 32]> = test_hook_env("FIREFLY_WT_CERT_SHA256")
        .map(|v| {
            v.split(',')
                .filter_map(|h| {
                    let bytes = hex::decode(h.trim().replace(':', "")).ok()?;
                    <[u8; 32]>::try_from(bytes.as_slice()).ok()
                })
                .collect()
        })
        .unwrap_or_default();

    let insecure = test_hook_env("FIREFLY_WT_INSECURE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let mut crypto = if insecure {
        log::warn!("FIREFLY_WT_INSECURE is set, WebTransport certificates are NOT verified");
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(DangerNoCertVerifier))
            .with_no_client_auth()
    } else if !pinned.is_empty() {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier {
                hashes: pinned,
                provider,
            }))
            .with_no_client_auth()
    } else {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        builder.with_root_certificates(roots).with_no_client_auth()
    };

    crypto.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
    Ok(crypto)
}

#[cfg(not(target_arch = "wasm32"))]
pub fn create_wt_client_endpoint() -> anyhow::Result<quinn::Endpoint> {
    create_wt_client_endpoint_for("0.0.0.0:0".parse()?)
}

#[cfg(not(target_arch = "wasm32"))]
fn create_wt_client_endpoint_for(bind: std::net::SocketAddr) -> anyhow::Result<quinn::Endpoint> {
    let quic_config = quinn::crypto::rustls::QuicClientConfig::try_from(wt_client_crypto()?)?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_config));

    let mut transport = quinn::TransportConfig::default();
    // Same budget as the WebSocket transport: three missed keepalives mean the network is gone.
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    client_config.transport_config(Arc::new(transport));

    let mut endpoint = quinn::Endpoint::client(bind)?;
    endpoint.set_default_client_config(client_config);
    Ok(endpoint)
}

/// Which transport an active connection is using.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveTransport {
    WebSocket,
    WebTransport,
}

impl ActiveTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            ActiveTransport::WebSocket => "websocket",
            ActiveTransport::WebTransport => "webtransport",
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
const WT_BACKOFF_BASE: Duration = Duration::from_secs(60);
#[cfg(not(target_arch = "wasm32"))]
const WT_BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);

/// Remembers WebTransport failures so `Auto` does not pay the handshake timeout on every
/// reconnect when UDP is blocked.
#[derive(Default, Debug)]
#[cfg(not(target_arch = "wasm32"))]
struct WtBackoff {
    failures: u32,
    retry_after_ms: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl WtBackoff {
    fn allowed(&self, now_ms: u64) -> bool {
        now_ms >= self.retry_after_ms
    }

    fn record_failure(&mut self, now_ms: u64) {
        self.failures = self.failures.saturating_add(1);
        let factor = 1u32 << self.failures.saturating_sub(1).min(5);
        let delay = (WT_BACKOFF_BASE * factor).min(WT_BACKOFF_MAX);
        self.retry_after_ms = now_ms + delay.as_millis() as u64;
    }

    fn record_success(&mut self) {
        self.failures = 0;
        self.retry_after_ms = 0;
    }
}

/// Jittered exponential backoff: `base * 2^(failures-1)`, capped at 30s, +/-20% jitter.
fn reconnect_delay(base: Duration, failures: u32) -> Duration {
    if failures <= 1 {
        return base;
    }
    let factor = 1u32 << (failures - 1).min(5);
    let delay = (base * factor).min(Duration::from_secs(30)).max(base);
    let jitter = (rng().next_u32() % 41) as f64 / 100.0 - 0.2;
    delay.mul_f64(1.0 + jitter)
}

enum EstablishedTransport {
    WebSocket(WsStream),
    #[cfg(not(target_arch = "wasm32"))]
    WebTransport(web_transport_quinn::Session),
}

#[cfg(not(target_arch = "wasm32"))]
fn wt_connect_timeout() -> Duration {
    std::env::var("FIREFLY_WT_CONNECT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(3))
}

/// Normalises any configured URL into the `https://` form WebTransport expects.
fn to_wt_url(url: &str) -> String {
    let url = url.trim_end_matches('/');
    for prefix in ["wss://", "ws://", "wt://", "webtransport://", "http://"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return format!("https://{rest}");
        }
    }
    url.to_string()
}

/// Normalises any configured URL into a `ws(s)://` form.
fn to_ws_url(url: &str) -> String {
    let url = url.trim_end_matches('/');
    for (prefix, replacement) in [
        ("https://", "wss://"),
        ("wt://", "wss://"),
        ("webtransport://", "wss://"),
        ("http://", "ws://"),
    ] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return format!("{replacement}{rest}");
        }
    }
    url.to_string()
}

use crate::{
    callbacks::FireflyWsClientCallback,
    db::{
        auth::get_claims_from_token,
        conversations::ConversationSettings,
        favourites::FavouriteMessagesStore,
        ffi_stores::FfiKeyStores,
        group_messages::GroupMessagesStore,
        group_stores::{GroupInfo, GroupInfoStore, GroupKeyPackageStore, SelfGroupKeyPackageStore},
        history_keys::HistoryKeysStore,
        keyvalue::{KEY_FCM_TOKEN, KEY_LAST_RECEIVED_MESSAGE_ID, KeyValueStore},
        message_requests::MessageRequestsStore,
        messages::{MessagesStore, UserMessage},
        search::{SearchEngine, SearchResultItem, SearchScope},
        setup_pool_from_path,
    },
    group::{FfiMlsClient, FfiMlsGroup, ReAddDecision},
    history::{
        compute_unencrypted_hash, decrypt_and_unpack_chunk, pack_messages_into_chunk,
        DEFAULT_CHUNK_SIZE, MAX_CHUNK_BYTES, history_chunk_url, validate_chunk_records,
    },
    storage::{FavouriteMessage, FavouriteMessageStorage},
    rt::CURRENT_CLIENT,
    utils::{
        HTTP_CLIENT, deserialize_proto, get_current_timestamp_microseconds_since_epoch,
        get_current_timestamp_millis_since_epoch, get_current_timestamp_seconds_since_epoch, rng,
        serialize_proto, write_url_comma_seperated,
    },
};


// Trait removed, imported from callbacks module

struct InternalSignalCallback {
    inner: Arc<dyn FireflyWsClientCallback>,
    signal_tx: tokio::sync::mpsc::Sender<crate::callbacks::GroupHistorySignal>,
}

#[async_trait::async_trait]
impl FireflyWsClientCallback for InternalSignalCallback {
    fn name(&self) -> &str { self.inner.name() }
    async fn get_access_token(&self) -> Option<String> { self.inner.get_access_token().await }
    async fn on_message(&self, message: UserMessage) { self.inner.on_message(message).await; }
    async fn on_group_message(&self, group_message: GroupMessage) { self.inner.on_group_message(group_message).await; }
    async fn on_group_message_updated(&self, message: GroupMessage) { self.inner.on_group_message_updated(message).await; }
    async fn on_group_joined(&self, group_id: u64) { self.inner.on_group_joined(group_id).await; }
    async fn on_call_signal(&self, signal: CallSignal) { self.inner.on_call_signal(signal).await; }
    async fn on_group_meeting_signal(&self, signal: GroupMeetingSignal) { self.inner.on_group_meeting_signal(signal).await; }
    async fn on_read_user_messages_upto(&self, read: ReadUserMessagesUpto) { self.inner.on_read_user_messages_upto(read).await; }
    /// Signals from the server (types 0-4) are handled by the connection's own history loop;
    /// the app only shows them and handles the client's local follow-ups (types 5-8).
    async fn on_group_history_signal(&self, signal: crate::callbacks::GroupHistorySignal) {
        let _ = self.signal_tx.send(signal.clone()).await;
        self.inner.on_group_history_signal(signal).await;
    }
    async fn on_group_updated(&self, group_id: u64) {
        self.inner.on_group_updated(group_id).await;
    }
    async fn on_group_members_changed(&self, group_id: u64, added: Vec<String>, removed: Vec<String>) {
        self.inner.on_group_members_changed(group_id, added, removed).await;
    }
    async fn on_unauthenticated(&self) {
        self.inner.on_unauthenticated().await;
    }
    async fn on_direct_backup_key_sync(&self, sync: firefly_protos::firefly::DirectBackupKeySync<'static>) {
        self.inner.on_direct_backup_key_sync(sync).await;
    }
    async fn on_direct_pin_snapshot(&self, peer: String, secret: firefly_protos::firefly::DirectPinSnapshotSecret<'static>) {
        self.inner.on_direct_pin_snapshot(peer, secret).await;
    }
    async fn on_transport_changed(&self, transport: String) {
        self.inner.on_transport_changed(transport).await;
    }
    async fn on_device_revoked(&self) {
        self.inner.on_device_revoked().await;
    }
    async fn on_device_limit_reached(&self, devices: Vec<RegisteredDevice>) {
        self.inner.on_device_limit_reached(devices).await;
    }
    async fn on_direct_history_request(&self, request: crate::callbacks::DirectHistoryRequest) {
        self.inner.on_direct_history_request(request).await;
    }
    async fn on_direct_history_page(&self, page: crate::callbacks::DirectHistoryPage) {
        self.inner.on_direct_history_page(page).await;
    }
    async fn on_own_device_trust_request(&self, request: crate::callbacks::OwnDeviceTrustRequest) {
        self.inner.on_own_device_trust_request(request).await;
    }
    async fn on_own_device_trust_changed(&self) {
        self.inner.on_own_device_trust_changed().await;
    }
}

/// A user's online status and when they were last active (Unix seconds, 0 when unknown or hidden).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserPresence {
    pub username: String,
    pub online: bool,
    pub last_seen_secs: u64,
}

/// The server answered that the user removed this device (HTTP 410).
#[derive(Debug)]
pub struct DeviceRevoked;

impl std::fmt::Display for DeviceRevoked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this device was removed from the account")
    }
}

impl std::error::Error for DeviceRevoked {}

/// One of the account's devices, as the server lists them.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RegisteredDevice {
    pub address_id: u64,
    pub device_id: u32,
    /// What the device called itself when it registered (empty for devices from before names).
    pub name: String,
    /// The device runs in a browser.
    pub web: bool,
    /// When it last connected, Unix milliseconds (about now while it is connected).
    pub last_connected_at_ms: u64,
}

impl RegisteredDevice {
    pub fn from_address(address: &firefly::Address<'_>) -> Self {
        Self {
            address_id: address.id,
            device_id: address.deviceId,
            name: address.name.to_string(),
            web: address.platform == 1,
            last_connected_at_ms: address.lastConnectedAt,
        }
    }
}

/// The account already has the most devices it may have (HTTP 409). This device waits until
/// the user removes one of `devices`; the server never signs one out to make room.
#[derive(Debug)]
pub struct DeviceLimitReached {
    pub devices: Vec<RegisteredDevice>,
}

impl std::fmt::Display for DeviceLimitReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the account already has {} devices; remove one to add this device", self.devices.len())
    }
}

impl std::error::Error for DeviceLimitReached {}

/// What a device calls itself unless the app names it (`set_device_name`).
fn default_device_name() -> String {
    if cfg!(target_arch = "wasm32") {
        return "Web browser".into();
    }
    match std::env::consts::OS {
        "linux" => "Linux",
        "windows" => "Windows",
        "macos" => "macOS",
        "android" => "Android",
        "ios" => "iOS",
        other => other,
    }
    .into()
}

pub struct Connection {
    sender_task: crate::rt::JoinHandle<()>,
    receiver_task: crate::rt::JoinHandle<()>,
    sender: Sender<Bytes>,
    #[cfg(not(target_arch = "wasm32"))]
    session: Option<web_transport_quinn::Session>,
    last_message_sent_ts_secs: Arc<AtomicU64>,
}

/// Upper bound for a length-prefixed WebTransport frame; the prefix is server-controlled.
const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
/// How often the WebSocket transport pings the server.
const WS_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// Silence after which the WebSocket connection is treated as dead (three missed pongs).
#[cfg(not(target_arch = "wasm32"))]
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Browsers cannot send WebSocket pings, so an idle connection is legitimately silent there;
/// the browser reports dead connections through `close` instead.
#[cfg(target_arch = "wasm32")]
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(u32::MAX as u64 / 1000);
/// Upper bound for opening a WebSocket connection (TCP + TLS + upgrade).
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Times a group message is encrypted again after the group moved on while it was being sent.
const STALE_EPOCH_RETRIES: u32 = 3;
/// How long a resend waits for the commits it missed, which the server pushes to every member.
const STALE_EPOCH_WAIT: Duration = Duration::from_secs(10);

impl Connection {
    pub fn new(
        callbacks: Arc<dyn FireflyWsClientCallback>,
        key_stores: Arc<FfiKeyStores>,
        pending_requests: PendingRequests,
        stream: WsStream,
        on_connection_closed: oneshot::Sender<()>,
        key_value_store: KeyValueStore,
        firefly_mls_client: Arc<FfiMlsClient>,
        group_info_store: GroupInfoStore,
        group_messages_store: GroupMessagesStore,
        history_keys_store: HistoryKeysStore,
        address_id: u64,
        device_id: u8,
        firefly_base_url: String,
        signal_tx: tokio::sync::mpsc::Sender<crate::callbacks::GroupHistorySignal>,
        group_activity: Arc<AtomicBool>,
    ) -> Self {
        let callbacks: Arc<dyn FireflyWsClientCallback> = Arc::new(InternalSignalCallback {
            inner: callbacks,
            signal_tx,
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Bytes>(100);
        let (mut ws_sender, mut ws_receiver) = stream.split();
        let sender2 = sender.clone();
        let id = callbacks.name().to_string();
        let receiver_task = crate::rt::spawn(CURRENT_CLIENT.scope(id.clone(), async move {
            loop {
                // The sender pings every WS_KEEPALIVE_INTERVAL and the server answers, so silence
                // means the network is gone (e.g. packets dropped) even though TCP hasn't noticed.
                let msg = match crate::rt::timeout(WS_IDLE_TIMEOUT, ws_receiver.next()).await {
                    Ok(Some(Ok(msg))) => msg,
                    Ok(Some(Err(err))) => {
                        log::info!("ws read failed: {}", err);
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        log::warn!("no data from the server for {:?}, dropping the connection", WS_IDLE_TIMEOUT);
                        break;
                    }
                };
                match msg {
                    Message::Binary(bytes) => {
                        let payload = bytes;
                        match deserialize_proto::<firefly::ServerMessage<'_>>(&payload) {
                            Ok(server_message) => {
                                if let Err(err) = on_server_message(
                                    server_message,
                                    &pending_requests,
                                    &key_stores,
                                    &callbacks,
                                    &key_value_store,
                                    &firefly_mls_client,
                                    &group_info_store,
                                    &group_messages_store,
                                    &history_keys_store,
                                    sender2.clone(),
                                    address_id,
                                    device_id,
                                    &firefly_base_url,
                                    &group_activity,
                                )
                                .await
                                {
                                    log::error!("failed to handle server message: {}", err);
                                }

                            }
                            Err(err) => log::error!("failed to deserialize message: {}", err),
                        }
                    }

                    Message::Close(close_frame) => {
                        log::info!("ws closed: {:?}", close_frame);
                        break;
                    }

                    // Keepalive replies; receiving them is what matters.
                    Message::Pong(_) | Message::Ping(_) => {}

                    _ => {
                        log::warn!("unhandled ws message type {:?}", msg);
                    }
                };
            }
            log::info!("ws receiver task finished");

            if on_connection_closed.send(()).is_err() {
                log::error!("unable to send on_connection_closed signal");
            }
        }));

        let last_message_sent_ts_secs =
            Arc::new(AtomicU64::new(get_current_timestamp_seconds_since_epoch()));

        let sender_task = {
            let last_message_sent_ts_secs = last_message_sent_ts_secs.clone();
            let id = id.clone();
            crate::rt::spawn(CURRENT_CLIENT.scope(id.clone(), async move {
                let mut keepalive = crate::rt::interval(WS_KEEPALIVE_INTERVAL);
                keepalive.tick().await;
                loop {
                    tokio::select! {
                        msg = receiver.recv() => {
                            let Some(msg) = msg else { break };
                            if let Err(err) = ws_sender.send(Message::Binary(msg)).await {
                                log::error!("failed to send message: {}", err);
                                break;
                            }
                            last_message_sent_ts_secs.store(
                                get_current_timestamp_seconds_since_epoch(),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                        }
                        // WebSocket-level ping: servers answer it with a pong automatically.
                        _ = keepalive.tick() => {
                            if let Err(err) = ws_sender.send(Message::Ping(Default::default())).await {
                                log::error!("failed to send keepalive ping: {}", err);
                                break;
                            }
                        }
                    }
                }
                log::info!("ws sender task finished");
            }))
        };
        {
            let ping_sender = sender.clone();
            let last_message_sent_ts_secs = last_message_sent_ts_secs.clone();

            let id = id.clone();
            crate::rt::spawn(CURRENT_CLIENT.scope(id, async move {
                loop {
                    crate::rt::sleep(Duration::from_secs(10)).await;

                    let now_secs = get_current_timestamp_seconds_since_epoch();
                    let last_sent_secs =
                        last_message_sent_ts_secs.load(std::sync::atomic::Ordering::Relaxed);

                    if now_secs - last_sent_secs < 30 {
                        continue;
                    }

                    let ping = vec![0u8; 64];
                    let ping = serialize_proto(&firefly::ClientMessage {
                        message: firefly::mod_ClientMessage::OneOfmessage::ping(ping.into()),
                    })
                    .unwrap();

                    if ping_sender.send(ping).await.is_err() {
                        break;
                    }
                }
            }));
        }
        Self {
            sender_task,
            receiver_task,
            sender,
            #[cfg(not(target_arch = "wasm32"))]
            session: None,
            last_message_sent_ts_secs,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_webtransport(
        callbacks: Arc<dyn FireflyWsClientCallback>,
        key_stores: Arc<FfiKeyStores>,
        pending_requests: PendingRequests,
        session: web_transport_quinn::Session,
        on_connection_closed: oneshot::Sender<()>,
        key_value_store: KeyValueStore,
        firefly_mls_client: Arc<FfiMlsClient>,
        group_info_store: GroupInfoStore,
        group_messages_store: GroupMessagesStore,
        history_keys_store: HistoryKeysStore,
        address_id: u64,
        device_id: u8,
        firefly_base_url: String,
        signal_tx: tokio::sync::mpsc::Sender<crate::callbacks::GroupHistorySignal>,
        group_activity: Arc<AtomicBool>,
    ) -> Self {
        let callbacks: Arc<dyn FireflyWsClientCallback> = Arc::new(InternalSignalCallback {
            inner: callbacks,
            signal_tx,
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<Bytes>(100);
        let sender2 = sender.clone();
        let id = callbacks.name().to_string();
        let pending_requests_for_sender = pending_requests.clone();

        let session_recv = session.clone();
        let receiver_task = crate::rt::spawn(CURRENT_CLIENT.scope(id.clone(), async move {
            while let Ok(mut uni_stream) = session_recv.accept_uni().await {
                let callbacks = callbacks.clone();
                let key_stores = key_stores.clone();
                let pending_requests = pending_requests.clone();
                let key_value_store = key_value_store.clone();
                let firefly_mls_client = firefly_mls_client.clone();
                let group_info_store = group_info_store.clone();
                let group_messages_store = group_messages_store.clone();
                let history_keys_store = history_keys_store.clone();
                let sender2 = sender2.clone();
                let firefly_base_url = firefly_base_url.clone();
                let group_activity = group_activity.clone();

                crate::rt::spawn(async move {
                    let mut len_buf = [0u8; 4];
                    while let Ok(()) = uni_stream.read_exact(&mut len_buf).await {
                        let len = u32::from_be_bytes(len_buf) as usize;
                        if len > MAX_FRAME_LEN {
                            log::error!("WT server frame of {} bytes exceeds the {} byte limit", len, MAX_FRAME_LEN);
                            break;
                        }
                        let mut payload = vec![0u8; len];
                        if uni_stream.read_exact(&mut payload).await.is_err() {
                            break;
                        }
                        match deserialize_proto::<firefly::ServerMessage<'_>>(&payload) {
                            Ok(server_message) => {
                                if let Err(err) = on_server_message(
                                    server_message,
                                    &pending_requests,
                                    &key_stores,
                                    &callbacks,
                                    &key_value_store,
                                    &firefly_mls_client,
                                    &group_info_store,
                                    &group_messages_store,
                                    &history_keys_store,
                                    sender2.clone(),
                                    address_id,
                                    device_id,
                                    &firefly_base_url,
                                    &group_activity,
                                )
                                .await
                                {
                                    log::error!("failed to handle WT server message: {}", err);
                                }
                            }
                            Err(err) => log::error!("failed to deserialize WT server message: {}", err),
                        }
                    }
                });
            }
            log::info!("WT receiver task finished");
            let _ = on_connection_closed.send(());
        }));

        let session_send = session.clone();
        let last_message_sent_ts_secs =
            Arc::new(AtomicU64::new(get_current_timestamp_seconds_since_epoch()));
        let sender_last_sent = last_message_sent_ts_secs.clone();
        let sender_task = crate::rt::spawn(CURRENT_CLIENT.scope(id.clone(), async move {
            // Streams are opened sequentially, so their QUIC stream ids preserve the order the
            // messages were queued in; the server dispatches uni streams in id order.
            while let Some(msg) = receiver.recv().await {
                let is_request = match deserialize_proto::<firefly::ClientMessage<'_>>(&msg) {
                    Ok(cm) => matches!(cm.message, firefly::mod_ClientMessage::OneOfmessage::request(_)),
                    Err(_) => false,
                };

                if is_request {
                    match session_send.open_bi().await {
                        Ok((mut send_stream, mut recv_stream)) => {
                            let _ = send_stream.write_all(&msg).await;
                            let _ = send_stream.finish();
                            let pending_requests = pending_requests_for_sender.clone();
                            crate::rt::spawn(async move {
                                let mut len_buf = [0u8; 4];
                                if recv_stream.read_exact(&mut len_buf).await.is_err() {
                                    return;
                                }
                                let len = u32::from_be_bytes(len_buf) as usize;
                                if len > MAX_FRAME_LEN {
                                    log::error!("WT response of {} bytes exceeds the {} byte limit", len, MAX_FRAME_LEN);
                                    return;
                                }
                                let mut buf = vec![0u8; len];
                                if recv_stream.read_exact(&mut buf).await.is_err() {
                                    return;
                                }
                                // Requests queued through `sender` still expect their reply via
                                // the pending request map, exactly like the WebSocket path.
                                if let Ok(server_msg) = deserialize_proto::<firefly::ServerMessage>(&buf) {
                                    if let firefly::mod_ServerMessage::OneOfmessage::response(response) = server_msg.message {
                                        let tx = pending_requests.lock().unwrap().remove(&response.id);
                                        if let (Some(tx), Ok(bytes)) = (tx, serialize_proto(&response)) {
                                            let _ = tx.send(bytes);
                                        }
                                    }
                                }
                            });
                        }
                        Err(err) => {
                            log::error!("failed to open WT bi stream: {}", err);
                            break;
                        }
                    }
                } else {
                    match session_send.open_uni().await {
                        Ok(mut send_stream) => {
                            if let Err(err) = send_stream.write_all(&msg).await {
                                log::error!("failed to write WT uni stream: {}", err);
                                break;
                            }
                            let _ = send_stream.finish();
                        }
                        Err(err) => {
                            log::error!("failed to open WT uni stream: {}", err);
                            break;
                        }
                    }
                }
                sender_last_sent.store(
                    get_current_timestamp_seconds_since_epoch(),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            log::info!("WT sender task finished");
        }));

        Self {
            sender_task,
            receiver_task,
            sender,
            session: Some(session),
            last_message_sent_ts_secs,
        }
    }

    /// Seconds since this connection last sent anything.
    pub fn idle_secs(&self) -> u64 {
        get_current_timestamp_seconds_since_epoch().saturating_sub(
            self.last_message_sent_ts_secs
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn is_webtransport(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.session.is_some();
        #[cfg(target_arch = "wasm32")]
        return false;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn session(&self) -> Option<web_transport_quinn::Session> {
        self.session.clone()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.sender_task.abort();
        self.receiver_task.abort();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(session) = &self.session {
            session.close(0u32.into(), b"connection dropped");
        }
        log::info!("dropping connection");
    }
}

type PendingRequests = Arc<std::sync::Mutex<HashMap<u32, oneshot::Sender<Bytes>>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TransportProtocol {
    #[default]
    Auto,
    WebSocket,
    WebTransport,
}

#[derive(Default, Clone, Debug)]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Initializing,
    Retrying,
    Connected,
    CheckingSetup,
}

#[derive(Default, Debug)]
pub struct HistoryImportPage {
    pub imported_count: usize,
    pub next_before: Option<u64>,
    pub has_more: bool,
    pub pending: bool,
}

pub struct FireflyWsClient {
    callbacks: Arc<dyn FireflyWsClientCallback>,
    retry_interval: Duration,
    firefly_base_url: String,
    firefly_base_ws_url: String,
    cdn_base_url: std::sync::RwLock<Option<String>>,
    history_work: tokio::sync::Mutex<()>,
    snapshot_work: tokio::sync::Mutex<()>,
    key_stores: Arc<FfiKeyStores>,

    key_value_store: KeyValueStore,

    connection: Arc<RwLock<Option<Connection>>>,
    last_connection_tried_timestamp: AtomicU64,

    pending_requests: PendingRequests,

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    request_timeout: Duration,
    stop_reconnecting: AtomicBool,

    state: Arc<std::sync::RwLock<ConnectionState>>,

    addressId: AtomicU64,
    group_messages_store: GroupMessagesStore,
    messages_store: MessagesStore,
    favourite_messages_store: FavouriteMessagesStore,
    pub history_keys_store: HistoryKeysStore,
    firefly_mls_client: Arc<tokio::sync::OnceCell<Arc<FfiMlsClient>>>,
    group_info_store: GroupInfoStore,
    self_group_key_packages_store: SelfGroupKeyPackageStore,
    group_key_packages_store: GroupKeyPackageStore,
    fully_initialized: AtomicBool,
    /// When setup last joined pending groups and re-added members (ms), so the connect that
    /// follows setup does not repeat it.
    groups_synced_at: AtomicU64,
    /// When this device last asked to be re-added to each group it is missing (ms), see
    /// `request_missing_group_re_adds`.
    re_adds_requested_at: std::sync::Mutex<HashMap<u64, u64>>,
    /// Set when the connection processed a live group message since the server's sync cursors
    /// were last updated (see `connect`).
    group_messages_since_sync_update: Arc<AtomicBool>,
    pool: SqlitePool,
    /// Ids of requests awaiting a response. 0 is never one: messages sent without waiting for an
    /// answer (the reply accepting a new session) carry request id 0, and a pending request with
    /// that id would take their response for its own.
    next_request_id: AtomicU32,
    last_connection_error: std::sync::Mutex<Option<String>>,
    pub transport: TransportProtocol,
    firefly_base_wt_url: Option<String>,
    message_requests_store: MessageRequestsStore,
    #[cfg(not(target_arch = "wasm32"))]
    wt_backoff: std::sync::Mutex<WtBackoff>,
    #[cfg(not(target_arch = "wasm32"))]
    wt_endpoints: std::sync::Mutex<(Option<quinn::Endpoint>, Option<quinn::Endpoint>)>,
    active_transport: std::sync::RwLock<Option<ActiveTransport>>,
    device_name: std::sync::RwLock<String>,
    /// Set while registration waits for the user to remove a device.
    device_limit: std::sync::RwLock<Option<Vec<RegisteredDevice>>>,
}

impl FireflyWsClient {
    pub async fn create(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
    ) -> anyhow::Result<Self> {
        Self::create_with_transport(
            firefly_base_url,
            firefly_base_ws_url,
            retry_interval_in_ms,
            callbacks,
            key_stores_pathname,
            request_timeout_in_ms,
            TransportProtocol::Auto,
        )
        .await
    }

    pub async fn create_webtransport(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
    ) -> anyhow::Result<Self> {
        Self::create_with_transport(
            firefly_base_url,
            firefly_base_ws_url,
            retry_interval_in_ms,
            callbacks,
            key_stores_pathname,
            request_timeout_in_ms,
            TransportProtocol::WebTransport,
        )
        .await
    }

    pub async fn create_with_transport(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
        transport: TransportProtocol,
    ) -> anyhow::Result<Self> {
        Self::create_inner(
            firefly_base_url,
            firefly_base_ws_url,
            None,
            retry_interval_in_ms,
            callbacks,
            key_stores_pathname,
            request_timeout_in_ms,
            transport,
        )
        .await
    }

    /// WebTransport first (`firefly_base_wt_url`), falling back to WebSocket
    /// (`firefly_base_ws_url`) when QUIC is unreachable.
    pub async fn create_with_endpoints(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        firefly_base_wt_url: Option<String>,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
    ) -> anyhow::Result<Self> {
        Self::create_inner(
            firefly_base_url,
            firefly_base_ws_url,
            firefly_base_wt_url.filter(|u| !u.trim().is_empty()),
            retry_interval_in_ms,
            callbacks,
            key_stores_pathname,
            request_timeout_in_ms,
            TransportProtocol::Auto,
        )
        .await
    }

    async fn create_inner(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        firefly_base_wt_url: Option<String>,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
        transport: TransportProtocol,
    ) -> anyhow::Result<Self> {
        let pool = setup_pool_from_path(&key_stores_pathname, 5).await?;
        let key_stores = Arc::new(FfiKeyStores::new(pool.clone()).await?);
        let key_value_store = KeyValueStore::new(pool.clone()).await?;

        let groups_store = GroupMessagesStore::new(pool.clone()).await?;
        let messages_store = MessagesStore::new(pool.clone()).await?;
        let favourite_messages_store = FavouriteMessagesStore::new(pool.clone()).await?;
        let self_group_key_packages_store = SelfGroupKeyPackageStore::new(pool.clone()).await?;
        let group_key_packages_store = GroupKeyPackageStore::new(pool.clone()).await?;
        let history_keys_store = HistoryKeysStore::new(pool.clone()).await?;

        let last_connection_established_timestamp = get_current_timestamp_millis_since_epoch();

        let group_info_store = GroupInfoStore::new(pool.clone()).await?;
        let message_requests_store = MessageRequestsStore::new(pool.clone()).await?;

        Ok(Self {
            pool,
            callbacks: callbacks.into(),
            retry_interval: Duration::from_millis(retry_interval_in_ms),
            firefly_base_url,
            firefly_base_ws_url,
            transport,
            cdn_base_url: std::sync::RwLock::new(
                std::env::var("FIREFLY_CDN_URL")
                    .or_else(|_| std::env::var("CDN_URL"))
                    .ok(),
            ),
            key_stores,
            last_connection_tried_timestamp: last_connection_established_timestamp.into(),

            pending_requests: Default::default(),
            request_timeout: Duration::from_millis(request_timeout_in_ms),
            connection: Default::default(),
            stop_reconnecting: AtomicBool::new(false),
            key_value_store,
            state: Default::default(),
            addressId: Default::default(),
            group_messages_store: groups_store,
            messages_store,
            favourite_messages_store,
            history_keys_store,
            history_work: tokio::sync::Mutex::new(()),
            snapshot_work: tokio::sync::Mutex::new(()),
            self_group_key_packages_store,
            group_key_packages_store,
            fully_initialized: AtomicBool::new(false),
            groups_synced_at: AtomicU64::new(0),
            re_adds_requested_at: std::sync::Mutex::new(HashMap::new()),
            group_messages_since_sync_update: Arc::new(AtomicBool::new(false)),
            firefly_mls_client: Default::default(),

            group_info_store,
            next_request_id: AtomicU32::new(1),
            last_connection_error: std::sync::Mutex::new(None),
            firefly_base_wt_url,
            message_requests_store,
            #[cfg(not(target_arch = "wasm32"))]
            wt_backoff: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            wt_endpoints: Default::default(),
            active_transport: Default::default(),
            device_name: std::sync::RwLock::new(default_device_name()),
            device_limit: Default::default(),
        })
    }
    pub async fn initialize_with_retrying(&self) -> anyhow::Result<()> {
        {
            let mut state = self.state.write().unwrap();
            if !matches!(*state, ConnectionState::Disconnected) {
                log::info!(
                    "initialize_with_retrying: already in state {:?}, skipping duplicate initialization",
                    *state
                );
                return Ok(());
            }
            *state = ConnectionState::CheckingSetup;
        }

        let id = self.callbacks.name().to_string();
        while !self
            .stop_reconnecting
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            CURRENT_CLIENT
                .scope(id.clone(), async {
                    log::info!("checking setup");
                    match self.check_setup().await {
                        Ok(_) => {
                            log::info!("setup check passed");
                            // break is tricky inside async block for loop
                        }
                        Err(err) if err.downcast_ref::<DeviceRevoked>().is_some() => {
                            self.on_device_revoked().await;
                        }
                        Err(err) => match err.downcast::<DeviceLimitReached>() {
                            Ok(limit) => {
                                let changed = {
                                    let mut current = self.device_limit.write().unwrap();
                                    let ids = |devices: &[RegisteredDevice]| devices.iter().map(|d| d.address_id).collect::<Vec<_>>();
                                    let changed = current.as_deref().map(ids) != Some(ids(&limit.devices));
                                    *current = Some(limit.devices.clone());
                                    changed
                                };
                                if changed {
                                    log::warn!("{limit}");
                                }
                                // On every attempt, so a listener that started late still hears it.
                                self.callbacks.on_device_limit_reached(limit.devices).await;
                            }
                            Err(err) => log::error!("failed to check setup: {:?}", err),
                        },
                    }
                })
                .await;

            if self.addressId.load(std::sync::atomic::Ordering::Relaxed) != 0 {
                if self.device_limit.write().unwrap().take().is_some() {
                    self.callbacks.on_device_limit_reached(Vec::new()).await;
                }
                break;
            }
            let waiting_for_removal = self.device_limit.read().unwrap().is_some();
            crate::rt::sleep(Duration::from_secs(if waiting_for_removal { 5 } else { 2 })).await;
        }

        {
            *self.state.write().unwrap() = ConnectionState::Initializing;
        }
        let mut consecutive_failures: u32 = 0;
        while !self
            .stop_reconnecting
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            CURRENT_CLIENT
                .scope(id.clone(), async {
                    {
                        *self.state.write().unwrap() = ConnectionState::Retrying;
                    }

                    self.last_connection_tried_timestamp.store(
                        get_current_timestamp_millis_since_epoch(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    // A registered device leaves the setup loop above even when setup failed (the
                    // server unreachable, the database busy): finish it before connecting, or the
                    // client never initializes (`connect` needs the group client setup creates).
                    if !self.fully_initialized.load(std::sync::atomic::Ordering::Relaxed) {
                        if let Err(err) = self.check_setup().await {
                            log::error!("failed to check setup: {err:#}");
                        }
                    }
                    let started = get_current_timestamp_millis_since_epoch();
                    let result = self.connect().await;
                    let lived_ms = get_current_timestamp_millis_since_epoch().saturating_sub(started);
                    // The server refuses (and drops) removed devices; the WebSocket handshake
                    // hides why from browsers, so ask before reconnecting.
                    if self.is_device_revoked().await {
                        self.on_device_revoked().await;
                        return;
                    }
                    // A connection that stayed up for a while resets the backoff.
                    if result.is_ok() && lived_ms > 30_000 {
                        consecutive_failures = 0;
                    } else {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                    }

                    if !self
                        .stop_reconnecting
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        crate::rt::sleep(reconnect_delay(self.retry_interval, consecutive_failures)).await;
                    }
                })
                .await;
        }

        {
            *self.state.write().unwrap() = ConnectionState::Disconnected;
        }

        Ok(())
    }

    /// The WebTransport URL to try first, if any. Browsers only get the WebSocket transport.
    fn wt_candidate(&self) -> Option<String> {
        if cfg!(target_arch = "wasm32") {
            return None;
        }
        if self.transport == TransportProtocol::WebSocket {
            return None;
        }
        let env_transport = std::env::var("FIREFLY_TRANSPORT")
            .or_else(|_| std::env::var("TRANSPORT"))
            .ok()
            .map(|v| v.to_ascii_lowercase());
        if self.transport == TransportProtocol::Auto
            && matches!(env_transport.as_deref(), Some("ws" | "websocket"))
        {
            return None;
        }
        if let Some(url) = &self.firefly_base_wt_url {
            return Some(to_wt_url(url));
        }
        let ws = &self.firefly_base_ws_url;
        let looks_wt = ws.starts_with("https://")
            || ws.starts_with("wt://")
            || ws.starts_with("webtransport://");
        let env_wt = matches!(env_transport.as_deref(), Some("wt" | "webtransport"));
        if self.transport == TransportProtocol::WebTransport || env_wt || looks_wt {
            Some(to_wt_url(ws))
        } else {
            None
        }
    }

    /// The WebSocket URL to fall back to, if any.
    fn ws_candidate(&self) -> Option<String> {
        if self.transport == TransportProtocol::WebTransport {
            return None;
        }
        Some(to_ws_url(&self.firefly_base_ws_url))
    }

    fn record_connection_error(&self, context: &str, err: &dyn std::fmt::Debug) {
        let err_str = format!("{context}: {err:?}");
        let mut last_err = self.last_connection_error.lock().unwrap();
        if last_err.as_ref() != Some(&err_str) {
            log::error!("{}", err_str);
            *last_err = Some(err_str);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wt_endpoint(&self, ipv6: bool) -> anyhow::Result<quinn::Endpoint> {
        let mut endpoints = self.wt_endpoints.lock().unwrap();
        let slot = if ipv6 { &mut endpoints.1 } else { &mut endpoints.0 };
        if let Some(endpoint) = slot {
            return Ok(endpoint.clone());
        }
        let bind: std::net::SocketAddr = if ipv6 {
            "[::]:0".parse()?
        } else {
            "0.0.0.0:0".parse()?
        };
        let endpoint = create_wt_client_endpoint_for(bind)?;
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Opens a QUIC connection to the WebTransport host, trying IPv4 before IPv6.
    async fn connect_quic(&self, parsed_url: &reqwest::Url) -> anyhow::Result<quinn::Connection> {
        let host_str = parsed_url.host_str().unwrap_or("localhost").to_string();
        let port = parsed_url.port().unwrap_or(443);
        let mut addrs: Vec<std::net::SocketAddr> =
            tokio::net::lookup_host(format!("{}:{}", host_str, port))
                .await?
                .collect();
        addrs.sort_by_key(|a| a.is_ipv6());
        addrs.dedup();
        if addrs.is_empty() {
            anyhow::bail!("could not resolve host {}:{}", host_str, port);
        }

        let sni = test_hook_env("WT_HOST").unwrap_or(host_str);
        let mut last_err = None;
        for addr in addrs {
            let endpoint = match self.wt_endpoint(addr.is_ipv6()) {
                Ok(e) => e,
                Err(err) => {
                    last_err = Some(err);
                    continue;
                }
            };
            match endpoint.connect(addr, &sni) {
                Ok(connecting) => match connecting.await {
                    Ok(conn) => return Ok(conn),
                    Err(err) => last_err = Some(err.into()),
                },
                Err(err) => last_err = Some(err.into()),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("QUIC connection failed")))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn connect_wt(&self, base_wt: &str, query: &str) -> anyhow::Result<web_transport_quinn::Session> {
        let mut base_wt = base_wt.trim_end_matches('/').to_string();
        if let Some(exp_h) = test_hook_env("WT_HOST") {
            base_wt = base_wt
                .replace("127.0.0.1", &exp_h)
                .replace("0.0.0.0", &exp_h);
        }
        let parsed_url = reqwest::Url::parse(&format!("{}/?{}", base_wt, query))?;
        let quic = self.connect_quic(&parsed_url).await?;
        let session = web_transport_quinn::Session::connect(quic, parsed_url).await?;
        Ok(session)
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn connect_ws(&self, base_ws: &str, query: &str) -> anyhow::Result<WsStream> {
        let url = format!("{}/?{}", base_ws.trim_end_matches('/'), query);
        // tokio-tungstenite's wss:// uses the process-wide rustls provider, which panics when
        // none is installed (the apps install one at startup; firefly-mcp and other hosts don't).
        let _ = rustls::crypto::ring::default_provider().install_default();
        // On a network that drops packets the TCP handshake alone can take minutes to fail,
        // which would hold up reconnecting once the network is back.
        let connected = crate::rt::timeout(WS_CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&url))
            .await
            .map_err(|_| anyhow::anyhow!("websocket connect timed out after {:?}", WS_CONNECT_TIMEOUT))?;
        match connected {
            Ok((stream, response)) => {
                log::debug!("websocket response headers: {:?}", response.headers());
                Ok(stream)
            }
            Err(err) => {
                if let tokio_tungstenite::tungstenite::error::Error::Http(ref resp) = err {
                    if resp.status() == 401 || resp.status() == 403 {
                        log::warn!("Connection rejected by server with HTTP status {}, invoking on_unauthenticated", resp.status());
                        self.callbacks.on_unauthenticated().await;
                    }
                }
                Err(err.into())
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn is_wt_auth_error(err: &anyhow::Error) -> bool {
        matches!(
            err.downcast_ref::<web_transport_quinn::ClientError>(),
            Some(web_transport_quinn::ClientError::HttpError(
                web_transport_quinn::ConnectError::ErrorStatus(status)
            )) if status.as_u16() == 401 || status.as_u16() == 403
        )
    }

    /// The browser hides the upgrade response, so a rejected token surfaces only as a failed
    /// connect; token refresh happens through `get_access_token` before each attempt.
    #[cfg(target_arch = "wasm32")]
    async fn connect_ws(&self, base_ws: &str, query: &str) -> anyhow::Result<WsStream> {
        let url = format!("{}/?{}", base_ws.trim_end_matches('/'), query);
        let stream = crate::rt::timeout(WS_CONNECT_TIMEOUT, crate::transport::connect(&url))
            .await
            .map_err(|_| anyhow::anyhow!("websocket connect timed out after {:?}", WS_CONNECT_TIMEOUT))??;
        Ok(stream)
    }

    /// WebTransport first, WebSocket as the fallback.
    async fn establish(&self, query: &str) -> anyhow::Result<EstablishedTransport> {
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
        let wt_url = self.wt_candidate();
        let ws_url = self.ws_candidate();

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(wt_url) = wt_url {
            let now = get_current_timestamp_millis_since_epoch();
            let allowed = ws_url.is_none() || self.wt_backoff.lock().unwrap().allowed(now);
            if allowed {
                let timeout = if ws_url.is_some() {
                    wt_connect_timeout()
                } else {
                    self.request_timeout.max(Duration::from_secs(15))
                };
                let result = match crate::rt::timeout(timeout, self.connect_wt(&wt_url, query)).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!("WebTransport handshake timed out after {:?}", timeout)),
                };
                match result {
                    Ok(session) => {
                        self.wt_backoff.lock().unwrap().record_success();
                        return Ok(EstablishedTransport::WebTransport(session));
                    }
                    Err(err) if Self::is_wt_auth_error(&err) => {
                        // Auth failures are not transport failures, never retry them on WS.
                        log::warn!("WebTransport rejected credentials, invoking on_unauthenticated");
                        self.callbacks.on_unauthenticated().await;
                        return Err(err);
                    }
                    Err(err) => {
                        self.wt_backoff
                            .lock()
                            .unwrap()
                            .record_failure(get_current_timestamp_millis_since_epoch());
                        self.record_connection_error("WebTransport connect failed", &err);
                        if ws_url.is_none() {
                            return Err(err);
                        }
                        log::info!("falling back to WebSocket");
                    }
                }
            }
        }

        let ws_url = ws_url.context("no transport url configured")?;
        match self.connect_ws(&ws_url, query).await {
            Ok(stream) => Ok(EstablishedTransport::WebSocket(stream)),
            Err(err) => {
                self.record_connection_error("WebSocket connect failed", &err);
                Err(err)
            }
        }
    }

    /// While on the WebSocket fallback, periodically checks whether UDP/QUIC is reachable again
    /// and returns once it is, so the caller can reconnect over WebTransport.
    #[cfg(target_arch = "wasm32")]
    async fn wait_for_wt_recovery(&self) {
        futures::future::pending().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn wait_for_wt_recovery(&self) {
        let Some(wt_url) = self.wt_candidate() else {
            return futures::future::pending().await;
        };
        if self.ws_candidate().is_none() {
            return futures::future::pending().await;
        }
        let Ok(parsed_url) = reqwest::Url::parse(&wt_url) else {
            return futures::future::pending().await;
        };
        loop {
            crate::rt::sleep(Duration::from_secs(30)).await;
            let now = get_current_timestamp_millis_since_epoch();
            if !self.wt_backoff.lock().unwrap().allowed(now) {
                continue;
            }
            // Avoid reconnecting while the user is actively doing something (e.g. a call).
            let idle = {
                let g = self.connection.read().await;
                g.as_ref().map(|c| c.idle_secs()).unwrap_or(0)
            };
            if idle < 30 {
                continue;
            }
            match crate::rt::timeout(wt_connect_timeout(), self.connect_quic(&parsed_url)).await {
                Ok(Ok(conn)) => {
                    conn.close(0u32.into(), b"probe");
                    self.wt_backoff.lock().unwrap().record_success();
                    log::info!("WebTransport reachable again, migrating off WebSocket");
                    return;
                }
                _ => {
                    self.wt_backoff
                        .lock()
                        .unwrap()
                        .record_failure(get_current_timestamp_millis_since_epoch());
                }
            }
        }
    }

    /// Messaging someone implicitly accepts them (mirrors `insert_user_messages` on the server).
    async fn note_implicit_accept(&self, to: &str, message_type: u32) {
        if message_type & firefly_protos::MESSAGE_TYPE_HIDDEN != 0 {
            return;
        }
        if self.get_self_username().await.is_ok_and(|me| me == to) {
            return;
        }
        if let Err(err) = self.message_requests_store.set_accepted(to, true).await {
            log::warn!("failed to cache implicit accept of {}: {:?}", to, err);
        }
    }

    /// Whether this account accepted `username` (local cache, works offline).
    pub async fn is_user_accepted(&self, username: &str) -> bool {
        if self.get_self_username().await.is_ok_and(|me| me == username) {
            return true;
        }
        self.message_requests_store
            .is_accepted(username)
            .await
            .unwrap_or(false)
    }

    pub async fn accepted_users(&self) -> anyhow::Result<Vec<String>> {
        self.message_requests_store.list().await
    }

    /// See [`MessageRequestsStore::mark_request_notified`].
    pub async fn mark_request_notified(&self, username: &str) -> anyhow::Result<bool> {
        self.message_requests_store
            .mark_request_notified(username)
            .await
    }

    async fn bearer_token(&self) -> anyhow::Result<String> {
        self.callbacks
            .get_access_token()
            .await
            .context("token not found")
    }

    /// Explicitly accepts (or un-accepts) `other`'s message request.
    pub async fn set_user_accepted(&self, other: &str, accepted: bool) -> anyhow::Result<()> {
        let token = self.bearer_token().await?;
        let mut url = reqwest::Url::parse(&format!("{}/user/accept", self.firefly_base_url))?;
        url.query_pairs_mut().append_pair("other", other);
        let request = if accepted {
            HTTP_CLIENT.post(url)
        } else {
            HTTP_CLIENT.delete(url)
        };
        let response = request.bearer_auth(token).send().await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        self.message_requests_store
            .set_accepted(other, accepted)
            .await
    }

    async fn fetch_accepted_users(&self, token: &str) -> anyhow::Result<Vec<String>> {
        let response = HTTP_CLIENT
            .get(format!("{}/user/accepted", self.firefly_base_url))
            .bearer_auth(token)
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        let body = response.bytes().await?;
        let accepted = deserialize_proto::<firefly::AcceptedUsers>(&body)?;
        Ok(accepted
            .usernames
            .into_iter()
            .map(|u| u.into_owned())
            .collect())
    }

    /// Syncs the accepted-users cache with the server. The first run after upgrading also
    /// backfills conversations recorded in this client's own message store, so existing
    /// contacts keep being able to call each other once the server enforces requests.
    pub async fn refresh_accepted_users(&self) -> anyhow::Result<Vec<String>> {
        let candidates = self.message_requests_store.users_messaged_by_me().await?;
        self.backfill_accepted_users(candidates, "message_requests_backfill_v1")
            .await?;
        let token = self.bearer_token().await?;
        let accepted = self.fetch_accepted_users(&token).await?;
        self.message_requests_store.replace_all(&accepted).await?;
        Ok(accepted)
    }

    /// One-time (per `flag_key`) accept of users this account already messaged before message
    /// requests existed. Apps that keep their message history elsewhere pass it in here.
    pub async fn backfill_accepted_users(
        &self,
        candidates: Vec<String>,
        flag_key: &str,
    ) -> anyhow::Result<()> {
        if self.key_value_store.get(flag_key).await.unwrap_or_default() == "1" {
            return Ok(());
        }
        let me = self.get_self_username().await.unwrap_or_default();
        let token = self.bearer_token().await?;
        let accepted = self.fetch_accepted_users(&token).await?;
        let mut all_ok = true;
        for other in candidates {
            if other.is_empty() || other == me || accepted.contains(&other) {
                continue;
            }
            if let Err(err) = self.set_user_accepted(&other, true).await {
                // A 4xx (e.g. a deleted account) will never succeed; don't retry it forever.
                let permanent = format!("{err}").contains("status: [4");
                if !permanent {
                    all_ok = false;
                }
                log::warn!("message request backfill failed for {}: {:?}", other, err);
            }
        }
        if all_ok {
            self.key_value_store.set(flag_key, "1").await?;
        }
        Ok(())
    }

    pub async fn get_requests_disabled(&self) -> anyhow::Result<bool> {
        let token = self.bearer_token().await?;
        let response = HTTP_CLIENT
            .get(format!("{}/user/privacy", self.firefly_base_url))
            .bearer_auth(token)
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        let body = response.bytes().await?;
        Ok(deserialize_proto::<firefly::MessageRequestSettings>(&body)?.requests_disabled)
    }

    pub async fn set_requests_disabled(&self, disabled: bool) -> anyhow::Result<()> {
        let token = self.bearer_token().await?;
        let body = serialize_proto(&firefly::MessageRequestSettings {
            requests_disabled: disabled,
        })?;
        let response = HTTP_CLIENT
            .put(format!("{}/user/privacy", self.firefly_base_url))
            .bearer_auth(token)
            .body(body.to_vec())
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        Ok(())
    }

    /// Whether the user hides their online status and last seen from others.
    pub async fn get_presence_hidden(&self) -> anyhow::Result<bool> {
        let token = self.bearer_token().await?;
        let response = HTTP_CLIENT
            .get(format!("{}/user/presence", self.firefly_base_url))
            .bearer_auth(token)
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        let body = response.bytes().await?;
        Ok(deserialize_proto::<firefly::PresenceSettings>(&body)?.hidden)
    }

    pub async fn set_presence_hidden(&self, hidden: bool) -> anyhow::Result<()> {
        let token = self.bearer_token().await?;
        let body = serialize_proto(&firefly::PresenceSettings { hidden })?;
        let response = HTTP_CLIENT
            .put(format!("{}/user/presence", self.firefly_base_url))
            .bearer_auth(token)
            .body(body.to_vec())
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        Ok(())
    }

    /// Presence of every member of a group, one entry per member (online on any device, last
    /// seen on the most recent one).
    pub async fn get_group_members_presence(&self, group_id: u64) -> anyhow::Result<Vec<UserPresence>> {
        let token = self.bearer_token().await?;
        let response = HTTP_CLIENT
            .get(format!("{}/group/members/status?groupId={}", self.firefly_base_url, group_id))
            .bearer_auth(token)
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }
        let body = response.bytes().await?;
        let status = deserialize_proto::<firefly::GroupMembersOnlineStatus>(&body)?;
        let mut by_user: std::collections::BTreeMap<String, UserPresence> = std::collections::BTreeMap::new();
        for member in status.members {
            let entry = by_user.entry(member.username.to_string()).or_insert_with(|| UserPresence {
                username: member.username.to_string(),
                online: false,
                last_seen_secs: 0,
            });
            entry.online |= member.is_online;
            entry.last_seen_secs = entry.last_seen_secs.max(member.last_connected_at);
        }
        Ok(by_user.into_values().collect())
    }

    pub fn current_transport(&self) -> Option<ActiveTransport> {
        *self.active_transport.read().unwrap()
    }

    /// The name this device registers with, shown in the account's device list. Set it before
    /// initializing.
    pub fn set_device_name(&self, name: &str) {
        *self.device_name.write().unwrap() = name.to_string();
    }

    /// The account's devices while registering this one waits for the user to remove one of
    /// them (`None` otherwise). Also reported through `on_device_limit_reached`.
    pub fn device_limit(&self) -> Option<Vec<RegisteredDevice>> {
        self.device_limit.read().unwrap().clone()
    }

    async fn connect(&self) -> anyhow::Result<()> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;

        let addressId = self.addressId.load(std::sync::atomic::Ordering::Relaxed);

        if addressId == 0 {
            return Err(anyhow::anyhow!("addressId is not set"));
        }

        let identity = self
            .key_stores
            .store()
            .identity_store
            .get_full_identity_key_pair()
            .await?;

        let device_id = identity.device_id;

        let last_synced_upto = self
            .key_value_store
            .get(KEY_LAST_RECEIVED_MESSAGE_ID)
            .await
            .unwrap_or_default()
            .parse::<u64>()
            .unwrap_or_default();

        let query = format!(
            "uid={}&device_id={}&last_synced_upto={}&token={}",
            addressId, device_id, last_synced_upto, token
        );

        let show_connecting = self.last_connection_error.lock().unwrap().is_none();
        if show_connecting {
            log::info!(
                "connecting (wt: {:?}, ws: {:?}) uid={} device_id={} last_synced_upto={}",
                self.wt_candidate(),
                self.ws_candidate(),
                addressId,
                device_id,
                last_synced_upto
            );
        }

        let established = self.establish(&query).await?;
        let active = match &established {
            EstablishedTransport::WebSocket(_) => ActiveTransport::WebSocket,
            #[cfg(not(target_arch = "wasm32"))]
            EstablishedTransport::WebTransport(_) => ActiveTransport::WebTransport,
        };

        {
            let mut last_err = self.last_connection_error.lock().unwrap();
            *last_err = None;
        }

        {
            *self.state.write().unwrap() = ConnectionState::Connected;
        }

        {
            *self.active_transport.write().unwrap() = Some(active);
        }

        log::info!("connected successfully via {}", active.as_str());
        self.callbacks
            .on_transport_changed(active.as_str().to_string())
            .await;

        let pending_requests = self.pending_requests.clone();
        let key_stores = self.key_stores.clone();
        let callbacks = self.callbacks.clone();

        {
            pending_requests.lock().unwrap().clear(); // cleanup for fresh connection
        }

        let (on_connection_closed_tx, on_connection_closed_rx) = oneshot::channel::<()>();

        let firefly_mls_client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is uninitialized")?;

        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::channel(100);
        {
            let mut g = self.connection.write().await;
            let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
            let device_id = device_id as u8;
            *g = Some(match established {
                EstablishedTransport::WebSocket(stream) => Connection::new(
                    callbacks,
                    key_stores,
                    pending_requests,
                    stream,
                    on_connection_closed_tx,
                    self.key_value_store.clone(),
                    firefly_mls_client.clone(),
                    self.group_info_store.clone(),
                    self.group_messages_store.clone(),
                    self.history_keys_store.clone(),
                    address_id,
                    device_id,
                    self.firefly_base_url.clone(),
                    signal_tx,
                    self.group_messages_since_sync_update.clone(),
                ),
                #[cfg(not(target_arch = "wasm32"))]
                EstablishedTransport::WebTransport(session) => Connection::new_webtransport(
                    callbacks,
                    key_stores,
                    pending_requests,
                    session,
                    on_connection_closed_tx,
                    self.key_value_store.clone(),
                    firefly_mls_client.clone(),
                    self.group_info_store.clone(),
                    self.group_messages_store.clone(),
                    self.history_keys_store.clone(),
                    address_id,
                    device_id,
                    self.firefly_base_url.clone(),
                    signal_tx,
                    self.group_messages_since_sync_update.clone(),
                ),
            });
        }

        if let Err(err) = self.sync_all_group_messages().await {
            log::error!("sync group messages failed: {:?}", err);
        }

        let synced_at = self.groups_synced_at.load(std::sync::atomic::Ordering::Relaxed);
        let synced_recently =
            crate::utils::get_current_timestamp_millis_since_epoch().saturating_sub(synced_at) < 60_000;
        if !synced_recently {
            if let Some(token) = self.callbacks.get_access_token().await {
                let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
                let _ = self.join_groups(&token, address_id, device_id as u8).await;
                let _ = self
                    .add_requested_re_add_group_members(&token, address_id, device_id as u8)
                    .await;
                if let Err(err) = self.process_pending_group_leaves(&token).await {
                    log::warn!("could not process pending group leaves: {err}");
                }
            }
        }

        if let Err(err) = self.refresh_accepted_users().await {
            log::warn!("failed to refresh accepted users: {:?}", err);
        }

        if let Some(token) = self.callbacks.get_access_token().await {
            if let Err(err) = self.bootstrap_own_device_trust(&token).await {
                log::warn!("could not list the account's devices to trust: {err:#}");
            }
        }
        if let Err(err) = self.announce_own_device().await {
            log::warn!("could not announce this device to the account's other devices: {err:#}");
        }

        let migrate_to_wt = async {
            if active == ActiveTransport::WebSocket {
                self.wait_for_wt_recovery().await
            } else {
                futures::future::pending::<()>().await
            }
        };

        tokio::select! {
            _ = on_connection_closed_rx => {},
            _ = async {
                while let Some(signal) = signal_rx.recv().await {
                    if let Err(e) = self.handle_group_history_signal(signal).await {
                        log::error!("auto handle_group_history_signal error: {:?}", e);
                    }
                }
            } => {},
            _ = migrate_to_wt => {
                self.connection.write().await.take();
            },
            // Daily per group: drop devices of other members that no longer exist. Runs beside the
            // connection (after a jitter, so devices don't all ask at once) instead of delaying it.
            _ = async {
                let jitter = rand::random::<u64>() % 60_000;
                crate::rt::sleep(Duration::from_millis(jitter)).await;
                match self.remove_gone_devices_from_groups(false).await {
                    Ok(0) => {}
                    Ok(changed) => log::info!("removed gone devices from {changed} groups"),
                    Err(err) => log::warn!("checking groups for gone devices failed: {err:?}"),
                }
                futures::future::pending::<()>().await
            } => {},
            // Renew the group credential while connected: an app left open for months must not
            // let it expire.
            _ = async {
                loop {
                    crate::rt::sleep(Duration::from_secs(60)).await;
                    let Some(token) = self.callbacks.get_access_token().await else { continue };
                    let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
                    if let Err(err) = self.renew_group_credential(&token, address_id, device_id as u8).await {
                        log::warn!("renewing the group credential failed: {err:#}");
                    }
                }
            } => {},
            // Keep the server's sync cursors current, at most once a minute, so a reconnect does
            // not re-push everything received during this session.
            _ = async {
                loop {
                    crate::rt::sleep(Duration::from_secs(60)).await;
                    if !self
                        .group_messages_since_sync_update
                        .swap(false, std::sync::atomic::Ordering::Relaxed)
                    {
                        continue;
                    }
                    let Some(token) = self.callbacks.get_access_token().await else {
                        self.group_messages_since_sync_update.store(true, std::sync::atomic::Ordering::Relaxed);
                        continue;
                    };
                    let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
                    if let Err(err) = self.update_group_commits(&token, address_id).await {
                        log::warn!("periodic group sync update failed: {err:?}");
                        self.group_messages_since_sync_update.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            } => {},
        }

        {
            *self.active_transport.write().unwrap() = None;
        }
        Ok(())
    }

    pub async fn dispose(&self) {
        self.stop_reconnecting
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.connection.write().await.take();
    }

    pub async fn request(&self, request: firefly::Request<'_>) -> anyhow::Result<Bytes> {
        #[cfg(not(target_arch = "wasm32"))]
        let maybe_session = {
            let g = self.connection.read().await;
            g.as_ref().and_then(|c| c.session())
        };

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(session) = maybe_session {
            let (mut send_stream, mut recv_stream) = session
                .open_bi()
                .await
                .context("failed to open WT bidirectional stream for request")?;

            let client_message = firefly::ClientMessage {
                message: firefly::mod_ClientMessage::OneOfmessage::request(request),
            };
            let payload = serialize_proto(&client_message)?;
            send_stream
                .write_all(&payload)
                .await
                .context("failed to write request payload to WT stream")?;
            send_stream
                .finish()
                .context("failed to finish WT write stream")?;

            let mut len_buf = [0u8; 4];
            recv_stream
                .read_exact(&mut len_buf)
                .await
                .context("failed to read response length from WT stream")?;
            let len = u32::from_be_bytes(len_buf) as usize;
            if len > MAX_FRAME_LEN {
                return Err(anyhow::anyhow!(
                    "WT response of {} bytes exceeds the {} byte limit",
                    len,
                    MAX_FRAME_LEN
                ));
            }
            let mut resp_buf = vec![0u8; len];
            recv_stream
                .read_exact(&mut resp_buf)
                .await
                .context("failed to read response payload from WT stream")?;

            let server_msg = deserialize_proto::<firefly::ServerMessage>(&resp_buf)
                .context("failed to deserialize server response from WT stream")?;

            if let firefly::mod_ServerMessage::OneOfmessage::response(response) = server_msg.message {
                let response_bytes = serialize_proto(&response)?;
                return Ok(Bytes::from(response_bytes));
            } else {
                return Err(anyhow::anyhow!("unexpected message received on WT RPC bi-stream"));
            }
        }
        {
            let (tx, rx) = oneshot::channel();
            let id = loop {
                let id = self.next_request_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if id != 0 {
                    break id;
                }
            };
            let mut request = request;
            request.id = id;

            {
                self.pending_requests.lock().unwrap().insert(id, tx);
            }

            self.send_request(request).await?;

            let bytes = rx.await?;
            Ok(bytes)
        }
    }

    pub async fn get_online_status(&self, usernames: Vec<String>) -> anyhow::Result<Vec<String>> {
        Ok(self
            .get_presence(usernames)
            .await?
            .into_iter()
            .filter(|p| p.online)
            .map(|p| p.username)
            .collect())
    }

    /// Online status and last seen of up to 32 users, in request order. Users who hide their
    /// presence (and every user on servers without last seen) report `last_seen_secs: 0`.
    pub async fn get_presence(&self, usernames: Vec<String>) -> anyhow::Result<Vec<UserPresence>> {
        if usernames.is_empty() {
            return Ok(vec![]);
        }

        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::userOnlineStatus(
                firefly::UserOnlineStatusRequest {
                    usernames: usernames.iter().map(|x| x.as_str().into()).collect(),
                },
            ),
            ..Default::default()
        };

        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;

        if let Some(err) = response.error {
            return Err(anyhow::anyhow!(
                "server error {}: {}",
                err.errorCode,
                err.error
            ));
        }

        match response.body {
            firefly::mod_Response::OneOfbody::userOnlineStatus(res) => Ok(usernames
                .into_iter()
                .take(32)
                .enumerate()
                .map(|(i, username)| UserPresence {
                    online: (res.online_bits & (1 << i)) != 0,
                    last_seen_secs: res.last_seen.get(i).copied().unwrap_or(0),
                    username,
                })
                .collect()),
            _ => Err(anyhow::anyhow!("unexpected response body")),
        }
    }

    async fn send_request(&self, request: firefly::Request<'_>) -> anyhow::Result<()> {
        let client_message = firefly::ClientMessage {
            message: firefly::mod_ClientMessage::OneOfmessage::request(request),
        };

        let g = self.connection.read().await;
        if let Some(conn) = &*g {
            conn.sender.send(serialize_proto(&client_message)?).await?;
            Ok(())
        } else {
            Err(anyhow::anyhow!("not connected"))
        }
    }

    pub async fn get_device_id(&self) -> u32 {
        self.key_stores
            .store()
            .identity_store
            .get_full_identity_key_pair()
            .await
            .map(|i| i.device_id as u32)
            .unwrap_or(0)
    }

    pub async fn get_self_username(&self) -> anyhow::Result<String> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;
        let claims = get_claims_from_token(&token)?;
        Ok(claims.uname)
    }

    pub fn generate_call_id(&self) -> u64 {
        rand::random::<u64>()
    }

    pub async fn send_call_signal(
        &self,
        call_id: u64,
        receiver_username: String,
        signal_type: firefly_protos::firefly::CallSignalType,
        sdp: String,
        candidate: String,
        sdp_m_line_index: i32,
        sdp_mid: String,
    ) -> anyhow::Result<()> {
        let sender_username = self.get_self_username().await?;
        let sender_device_id = self.get_device_id().await;

        let call_signal = firefly_protos::firefly::CallSignal {
            call_id,
            sender_username: std::borrow::Cow::Owned(sender_username),
            receiver_username: std::borrow::Cow::Owned(receiver_username),
            type_pb: signal_type,
            sdp: std::borrow::Cow::Owned(sdp),
            candidate: std::borrow::Cow::Owned(candidate),
            sdp_m_line_index,
            sdp_mid: std::borrow::Cow::Owned(sdp_mid),
            sender_device_id,
            ..Default::default()
        };

        let client_message = firefly_protos::firefly::ClientMessage {
            message: firefly_protos::firefly::mod_ClientMessage::OneOfmessage::callSignal(
                call_signal,
            ),
        };

        let g = self.connection.read().await;
        if let Some(conn) = &*g {
            conn.sender.send(serialize_proto(&client_message)?).await?;
            Ok(())
        } else {
            Err(anyhow::anyhow!("Websocket connection is offline"))
        }
    }

    pub async fn initiate_call(
        &self,
        call_id: u64,
        receiver_username: String,
        sdp_offer: String,
    ) -> anyhow::Result<()> {
        self.send_call_signal(
            call_id,
            receiver_username,
            firefly_protos::firefly::CallSignalType::CALL_REQUEST,
            sdp_offer,
            "".to_string(),
            0,
            "".to_string(),
        )
        .await
    }

    pub async fn accept_call(
        &self,
        call_id: u64,
        caller_username: String,
        sdp_answer: String,
    ) -> anyhow::Result<()> {
        self.send_call_signal(
            call_id,
            caller_username,
            firefly_protos::firefly::CallSignalType::CALL_ANSWER,
            sdp_answer,
            "".to_string(),
            0,
            "".to_string(),
        )
        .await
    }

    pub async fn reject_call(&self, call_id: u64, caller_username: String) -> anyhow::Result<()> {
        self.send_call_signal(
            call_id,
            caller_username,
            firefly_protos::firefly::CallSignalType::CALL_REJECT,
            "".to_string(),
            "".to_string(),
            0,
            "".to_string(),
        )
        .await
    }

    pub async fn cancel_call(&self, call_id: u64, receiver_username: String) -> anyhow::Result<()> {
        self.send_call_signal(
            call_id,
            receiver_username,
            firefly_protos::firefly::CallSignalType::CALL_CANCEL,
            "".to_string(),
            "".to_string(),
            0,
            "".to_string(),
        )
        .await
    }

    pub async fn hangup_call(&self, call_id: u64, other_username: String) -> anyhow::Result<()> {
        self.send_call_signal(
            call_id,
            other_username,
            firefly_protos::firefly::CallSignalType::CALL_HANGUP,
            "".to_string(),
            "".to_string(),
            0,
            "".to_string(),
        )
        .await
    }

    pub async fn send_ice_candidate(
        &self,
        call_id: u64,
        other_username: String,
        candidate: String,
        sdp_mid: String,
        sdp_m_line_index: i32,
    ) -> anyhow::Result<()> {
        self.send_call_signal(
            call_id,
            other_username,
            firefly_protos::firefly::CallSignalType::CALL_ICECANDIDATE,
            "".to_string(),
            candidate,
            sdp_m_line_index,
            sdp_mid,
        )
        .await
    }

    /// Encrypts `payload` for one device. SQLite can report `database is locked` when an incoming
    /// message updates the same session concurrently; the session write is atomic, so retrying
    /// from the stored state is safe.
    async fn create_encrypted_message(
        &self,
        address: ProtocolAddress,
        addressId: u64,
        settings: u32,
        payload: Vec<u8>,
    ) -> anyhow::Result<firefly::UserMessage<'static>> {
        let mut delay = Duration::from_millis(50);
        for attempt in 1..=4 {
            match self
                .create_encrypted_message_once(address.clone(), addressId, settings, payload.clone())
                .await
            {
                Err(err) if attempt < 4 && format!("{err:#}").contains("database is locked") => {
                    log::warn!("encrypt for {} hit a locked database, retrying (attempt {})", address, attempt);
                    crate::rt::sleep(delay).await;
                    delay *= 3;
                }
                result => return result,
            }
        }
        unreachable!("the last attempt always returns")
    }

    /// Encrypts for one device and, when its stored session can no longer be used, starts a fresh
    /// one from the device's current pre key bundle and tries again. libsignal refuses a session
    /// the other device never acknowledged once it is 30 days old ("stale unacknowledged
    /// session"): a contact's device that went away without ever replying leaves one behind, and
    /// failing on it blocked every message to that contact. `Err` means the device has no usable
    /// session even then (it is gone from the server, or its bundle is bad).
    async fn create_encrypted_message_refreshing(
        &self,
        address: ProtocolAddress,
        addressId: u64,
        settings: u32,
        payload: Vec<u8>,
        username: &str,
        token: &str,
    ) -> anyhow::Result<firefly::UserMessage<'static>> {
        let err = match self
            .create_encrypted_message(address.clone(), addressId, settings, payload.clone())
            .await
        {
            Ok(message) => return Ok(message),
            Err(err) => err,
        };
        log::warn!("encrypt for {} failed ({:#}), fetching its current pre key bundle", address, err);
        let added = self
            .get_and_process_pre_key_bundles_per_ids(&[addressId], Some(&[username]), token)
            .await?;
        if !added.contains(&addressId) {
            return Err(err.context(format!("no pre key bundle for {} (address {})", address, addressId)));
        }
        self.create_encrypted_message(address, addressId, settings, payload).await
    }

    async fn create_encrypted_message_once(
        &self,
        address: ProtocolAddress,
        addressId: u64,
        settings: u32,
        payload: Vec<u8>,
    ) -> anyhow::Result<firefly::UserMessage<'static>> {
        let fromId = self.addressId.load(std::sync::atomic::Ordering::Relaxed);

        if fromId == 0 {
            return Err(anyhow::anyhow!("self.addressId not set"));
        }

        let hashValue = firefly_protos::message_hash(&payload);
        let cipher = self
            .key_stores
            .encrypt(address, payload)
            .await
            .map_err(|err| anyhow::anyhow!(err))?;

        let message = firefly::UserMessage {
            id: get_current_timestamp_microseconds_since_epoch(),
            toId: addressId,
            fromId,
            text: cipher.cipher_text.into(),
            type_pb: cipher.ty as u32,
            settings,
            fromUsername: Default::default(),
            fromDeviceId: Default::default(),

            hashValue,
        };

        Ok(message)
    }

    async fn create_conversation(
        &self,
        to: &str,
        settings: u64,
        token: &str,
    ) -> anyhow::Result<ConversationSettings> {
        let url = format!(
            "{}/user/conversation?other={}&settings={}&merge=true",
            self.firefly_base_url, to, settings
        );

        let response = HTTP_CLIENT.post(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}]: {}",
                response.status(),
                response.text().await?
            ));
        }

        self.key_stores
            .store()
            .conversation_store
            .set_conversation(to, ConversationSettings::new(settings))
            .await?;

        Ok(ConversationSettings::new(settings))
    }

    pub async fn read_user_messages_upto(
        &self,
        other: String,
        upto_message_id: u64,
    ) -> anyhow::Result<()> {
        let read_msg = firefly_protos::firefly::ReadUserMessagesUpto {
            other: std::borrow::Cow::Owned(other),
            uptoMessageId: upto_message_id,
        };

        let client_message = firefly_protos::firefly::ClientMessage {
            message: firefly_protos::firefly::mod_ClientMessage::OneOfmessage::readUserMessagesUpto(
                read_msg,
            ),
        };

        let g = self.connection.read().await;
        if let Some(conn) = &*g {
            conn.sender.send(serialize_proto(&client_message)?).await?;
            Ok(())
        } else {
            Err(anyhow::anyhow!("Websocket connection is offline"))
        }
    }

    pub async fn encrypt_and_send(
        &self,
        to: String,
        payload: Vec<u8>,
    ) -> anyhow::Result<UserMessage> {
        self.encrypt_and_send_with_type(to, payload, 0).await
    }

    pub async fn encrypt_and_send_with_type(
        &self,
        to: String,
        payload: Vec<u8>,
        message_type: u32,
    ) -> anyhow::Result<UserMessage> {
        let result = self.encrypt_and_send_internal(&to, &payload, message_type).await;
        if result.is_ok() {
            self.note_implicit_accept(&to, message_type).await;
        }
        match result {
            Ok(msg) => Ok(msg),
            Err(err) => {
                let err_str = err.to_string();
                if err_str.contains("invalid from_address")
                    || err_str.contains("Sender address is invalid or rotated")
                    || err_str.contains("400")
                {
                    log::warn!("encrypt_and_send failed with sender address error, re-registering device address: {err}");
                    self.fully_initialized
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                    if let Err(re_reg_err) = self.check_setup().await {
                        log::error!("failed to re-register device address during recovery: {re_reg_err}");
                        return Err(err);
                    }
                    log::info!("re-registered device address successfully, retrying encrypt_and_send");
                    let retried = self.encrypt_and_send_internal(&to, &payload, message_type).await;
                    if retried.is_ok() {
                        self.note_implicit_accept(&to, message_type).await;
                    }
                    return retried;
                }
                Err(err)
            }
        }
    }

    pub async fn encrypt_and_send_pinned(
        &self,
        to: String,
        payload: Vec<u8>,
    ) -> anyhow::Result<UserMessage> {
        self.encrypt_and_send_with_type(to, payload, firefly_protos::MESSAGE_TYPE_PINNED).await
    }

    async fn encrypt_and_send_internal(
        &self,
        to: &str,
        payload: &[u8],
        message_type: u32,
    ) -> anyhow::Result<UserMessage> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;

        let store = self.key_stores.store();

        let _settings =
            if let Some(settings) = store.conversation_store.get_conversation(to).await? {
                settings
            } else {
                self.create_conversation(to, 1, &token).await?
            };
        let address_store = &self.key_stores.store().address_store;

        let other_addresses = address_store.get(to).await?;

        if other_addresses.is_empty() {
            self.get_and_process_all_pre_key_bundles_of_user(to, &token)
                .await?;
        }

        let other_addresses = self.key_stores.store().address_store.get(to).await?;
        if other_addresses.is_empty() {
            return Err(anyhow::anyhow!("no addresses found for user {}", to));
        }

        let claims = get_claims_from_token(&token)?;
        let self_username = claims.uname;

        let self_addresses = address_store.get(&self_username).await?;

        let mut message_entries = firefly::UploadUserMessage::default();

        // Hidden protocol messages (pin snapshots, ...) must not count as accepting `to`.
        let message_settings = if message_type & firefly_protos::MESSAGE_TYPE_HIDDEN != 0 {
            firefly_protos::USER_MESSAGE_SETTINGS_PROTOCOL
        } else {
            0
        };
        let self_message_settings = 1;

        let mut effective_payload = payload.to_vec();
        let mut effective_type = message_type;

        if let Ok(mut inner) = deserialize_proto::<firefly::UserMessageInner>(&effective_payload) {
            let inner_type = inner.message_type | match &inner.message {
                firefly::mod_UserMessageInner::OneOfmessage::messagePayload(p) => p.message_type,
                _ => 0,
            };
            effective_type |= inner_type;
            if message_type != 0 {
                inner.message_type |= message_type;
                if let firefly::mod_UserMessageInner::OneOfmessage::messagePayload(ref mut p) = inner.message {
                    p.message_type |= message_type;
                }
                if let Ok(ser) = serialize_proto(&inner) {
                    effective_payload = ser.to_vec();
                }
            }
        } else if message_type != 0 {
            let inner = firefly::UserMessageInner {
                message: firefly::mod_UserMessageInner::OneOfmessage::messagePayload(
                    firefly::MessagePayload {
                        text: String::from_utf8_lossy(payload).into_owned().into(),
                        files: None,
                        ext: firefly::mod_MessagePayload::OneOfext::None,
                        message_type,
                    },
                ),
                nonce: rng().next_u32(),
                message_type,
            };
            if let Ok(ser) = serialize_proto(&inner) {
                effective_payload = ser.to_vec();
            }
        }

        // One device that can't be encrypted for (gone, or a session it never acknowledged) must
        // not hold back the message from the others; the server's answer below drops the
        // addresses it no longer knows and names any device we missed.
        for address in other_addresses.iter() {
            match self
                .create_encrypted_message_refreshing(
                    ProtocolAddress::new(to.to_string(), DeviceId::new(address.device_id)?),
                    address.address_id,
                    message_settings,
                    effective_payload.clone(),
                    to,
                    &token,
                )
                .await
            {
                Ok(message) => message_entries.messages.push(message),
                Err(err) => log::warn!(
                    "not encrypting for {}'s device {} (address {}): {:#}",
                    to,
                    address.device_id,
                    address.address_id,
                    err
                ),
            }
        }
        if message_entries.messages.is_empty() {
            // Every cached device failed: start over from the devices the server knows now.
            log::warn!("no cached device of {} could be encrypted for, fetching fresh pre key bundles", to);
            for address in &other_addresses {
                let _ = address_store.delete_by_id(address.address_id).await;
            }
            self.get_and_process_all_pre_key_bundles_of_user(to, &token).await?;
            for address in address_store.get(to).await? {
                let message = self
                    .create_encrypted_message(
                        ProtocolAddress::new(to.to_string(), DeviceId::new(address.device_id)?),
                        address.address_id,
                        message_settings,
                        effective_payload.clone(),
                    )
                    .await?;
                message_entries.messages.push(message);
            }
            if message_entries.messages.is_empty() {
                return Err(anyhow::anyhow!("no addresses found for user {}", to));
            }
        }
        let self_message_payload = serialize_proto(&firefly::UserMessageInner {
            message: firefly::mod_UserMessageInner::OneOfmessage::selfMessage(
                firefly::SelfUserMessage {
                    to: to.to_string().into(),
                    inner: effective_payload.clone().into(),
                },
            ),
            nonce: rng().next_u32(),
            message_type: effective_type,
        })?
        .to_vec();
        {
            for address in self_addresses.iter() {
                let message = self.create_encrypted_message(
                    ProtocolAddress::new(self_username.clone(), DeviceId::new(address.device_id)?),
                    address.address_id,
                    self_message_settings,
                    self_message_payload.clone(),
                );
                match message.await {
                    Ok(m) => message_entries.messages.push(m),
                    Err(e) => {
                        log::warn!(
                            "Failed to encrypt self-sync message for device {}: {}",
                            address.device_id,
                            e
                        );
                    }
                }
            }
        }
        let bytes = self
            .request(firefly::Request {
                payload: firefly::mod_Request::OneOfpayload::uploadUserMessage(message_entries),
                id: 0,
            })
            .await?;
        let response = deserialize_proto::<firefly::Response<'_>>(&bytes)?;

        if let Some(error) = response.error {
            return Err(anyhow::anyhow!("[{}], {}", error.errorCode, error.error));
        }

        let mut more_addresses_to_send_to = Vec::new();
        // The id the server gave the message: every copy of it has this id (since server v14),
        // so this device keeps it too and an edit, delete or reaction naming it matches
        // everywhere. Its own clock is only the fallback.
        let mut message_id: Option<u64> = None;

        let mut addresses_to_not_send_to = self_addresses.clone();
        addresses_to_not_send_to.extend_from_slice(&other_addresses);

        if let firefly::mod_Response::OneOfbody::userMessageUploaded(body) = response.body {
            log::info!("uploaded messages: {:?}", body);
            // If body.messageIds is empty (all target addresses were stale/rotated), refresh pre_key_bundles
            if body.messageIds.is_empty() {
                log::warn!("received empty messageIds from server, purging cached addresses for {} and fetching fresh pre_key_bundles", to);
                for addr in &other_addresses {
                    let _ = address_store.delete_by_id(addr.address_id).await;
                }
                self.get_and_process_all_pre_key_bundles_of_user(to, &token).await?;
                let fresh_addresses = address_store.get(to).await?;
                for addr in fresh_addresses {
                    if addr.username != self_username {
                        more_addresses_to_send_to.push(addr.address_id);
                    }
                }
            } else {
                for ids in body.messageIds {
                    if ids.id == 0 && ids.to != 0 {
                        more_addresses_to_send_to.push(ids.to);
                    } else {
                        if !ids.is_self && message_id.is_none() {
                            message_id = Some(ids.id);
                        }
                        if let Some(index) = addresses_to_not_send_to
                            .iter()
                            .position(|x| x.address_id == ids.to)
                        {
                            addresses_to_not_send_to.swap_remove(index);
                        }
                    }
                }
            }
        } else {
            return Err(anyhow::anyhow!("unexpected or empty body returned"));
        }

        for id in addresses_to_not_send_to {
            let _ = address_store.delete_by_id(id.address_id).await;
        }

        if more_addresses_to_send_to.is_empty() {
            return Ok(UserMessage {
                id: message_id.unwrap_or_else(get_current_timestamp_microseconds_since_epoch),
                other: to.to_string(),
                message: effective_payload,
                sent_by_other: false,
                message_type: effective_type,
            });
        }

        // The server may only rotate us onto new devices of the recipient or of ourselves
        // (self-sync copies); anything else would leak the plaintext to a third party.
        let allowed_usernames = [to, self_username.as_str()];
        self.get_and_process_pre_key_bundles_per_ids(
            &more_addresses_to_send_to,
            Some(&allowed_usernames[..]),
            &token,
        )
        .await?;

        let mut upload_request = firefly::UploadUserMessage::default();
        for addressId in more_addresses_to_send_to {
            let address = store.address_store.get_by_id(addressId).await?;
            if let Some(address) = address {
                if address.username != to && address.username != self_username {
                    log::warn!(
                        "ignoring server-requested address {} of {}: not {} or a sibling device",
                        addressId,
                        address.username,
                        to
                    );
                    continue;
                }
                let is_self = address.username == self_username;
                let protocol_address =
                    ProtocolAddress::new(address.username, DeviceId::new(address.device_id)?);
                let (settings, payload) = if is_self {
                    (self_message_settings, self_message_payload.clone())
                } else {
                    (message_settings, effective_payload.clone())
                };
                let username = protocol_address.name().to_string();
                // The first upload already reached the recipient's other devices: failing here
                // would have the message resent to them, so a device that still can't be
                // encrypted for is left out.
                match self
                    .create_encrypted_message_refreshing(
                        protocol_address,
                        address.address_id,
                        settings,
                        payload,
                        &username,
                        &token,
                    )
                    .await
                {
                    Ok(m) => upload_request.messages.push(m),
                    Err(e) => log::warn!(
                        "failed to encrypt for server-requested address {} of {}: {:#}",
                        addressId,
                        username,
                        e
                    ),
                }
            } else {
                continue;
            }
        }

        let bytes = self
            .request(firefly::Request {
                id: 0,
                payload: firefly::mod_Request::OneOfpayload::uploadUserMessage(upload_request),
            })
            .await?;
        let response = deserialize_proto::<firefly::Response<'_>>(&bytes)?;

        if let Some(error) = response.error {
            return Err(anyhow::anyhow!("[{}], {}", error.errorCode, error.error));
        }

        if let firefly::mod_Response::OneOfbody::userMessageUploaded(uploaded) = response.body {
            log::info!("uploaded messages: {:?}", uploaded);
            if message_id.is_none() {
                message_id = uploaded.messageIds.iter().find(|ids| ids.id != 0 && !ids.is_self).map(|ids| ids.id);
            }
        }

        Ok(UserMessage {
            id: message_id.unwrap_or_else(get_current_timestamp_microseconds_since_epoch),
            other: to.to_string(),
            message: effective_payload,
            sent_by_other: false,
            message_type: effective_type,
        })
    }

    async fn get_and_process_all_pre_key_bundles_of_user(
        &self,
        to: &str,
        token: &str,
    ) -> anyhow::Result<()> {
        let url = format!("{}/user/preKeyBundles?other={}", self.firefly_base_url, to);

        let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let body = response.bytes().await?;

        let entries = deserialize_proto::<firefly::PreKeyBundleEntries>(&body)?.entries;

        // The server is untrusted: it must not be able to slip another user's
        // bundle (or address) into the set of devices we encrypt `to`'s messages for.
        self.process_pre_key_bundle_entries(entries, |entry| entry.username == to)
            .await?;

        Ok(())
    }

    /// Processes server-supplied pre key bundles, registering an address only when its
    /// bundle passed `accept` and was processed into a session. Returns the added address ids.
    async fn process_pre_key_bundle_entries(
        &self,
        entries: Vec<firefly::PreKeyBundleEntry<'_>>,
        accept: impl Fn(&firefly::PreKeyBundleEntry<'_>) -> bool,
    ) -> anyhow::Result<Vec<u64>> {
        let mut added = Vec::with_capacity(entries.len());
        for entry in entries {
            if !accept(&entry) {
                log::warn!(
                    "rejecting key_bundle {} {} {} {}: not requested",
                    entry.id,
                    entry.address,
                    entry.username,
                    entry.device_id
                );
                continue;
            }

            let Some(bundle) = entry.bundle else {
                log::warn!(
                    "failed to process key_bundle {} {} {} {}: no bundle",
                    entry.id,
                    entry.address,
                    entry.username,
                    entry.device_id
                );

                continue;
            };

            if bundle.deviceId != entry.device_id {
                log::warn!(
                    "rejecting key_bundle {} {} {} {}: bundle is for device {}",
                    entry.id,
                    entry.address,
                    entry.username,
                    entry.device_id,
                    bundle.deviceId
                );
                continue;
            }

            if let Err(err) = self
                .key_stores
                .process_pre_key_bundle(entry.username.to_string(), bundle.into())
                .await
            {
                log::warn!(
                    "failed to process key_bundle {} {} {} {}: {err}",
                    entry.id,
                    entry.address,
                    entry.username,
                    entry.device_id
                );
                continue;
            }

            self.key_stores
                .store()
                .address_store
                .add(entry.address, &entry.username, entry.device_id as u8)
                .await?;
            added.push(entry.address);
        }

        Ok(added)
    }

    async fn sync_all_group_messages(&self) -> anyhow::Result<()> {
        const LIMIT: usize = 100;
        let addressId = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        if addressId == 0 {
            return Err(anyhow::anyhow!("addressId is not set"));
        }

        let firefly_mls_client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;

        loop {
            let token = self
                .callbacks
                .get_access_token()
                .await
                .context("token not found")?;
            let last_messages = self.group_messages_store.get_all_last_messages().await?;

            if last_messages.is_empty() {
                break;
            }

            let mut groupRequests = firefly::GroupSyncRequests::default();

            for last_message in &last_messages {
                let mut request = firefly::GroupSyncRequest::default();
                request.group_id = last_message.group_id;
                request.start_after = last_message.id;
                groupRequests.requests.push(request);
            }

            let body = serialize_proto(&groupRequests)?;

            let url = format!(
                "{}/group/sync?address={}&limit={}",
                self.firefly_base_url, addressId, LIMIT
            );
            let response = HTTP_CLIENT
                .post(url)
                .bearer_auth(&token)
                .body(body)
                .send()
                .await?;

            if !response.status().is_success() {
                return Err(anyhow::anyhow!(
                    "unexpected status [{}]: {}",
                    response.status(),
                    response.text().await?
                ));
            }

            let body = response.bytes().await?;
            let messages = deserialize_proto::<firefly::GroupMessages>(&body)?;
            let messages_len = messages.messages.len();
            for message in messages.messages {
                if let Err(err) = on_group_message(
                    &message,
                    firefly_mls_client,
                    &self.group_info_store,
                    &self.group_messages_store,
                    &self.history_keys_store,
                    &self.key_value_store,
                    &self.callbacks,
                    false,
                    &CommitReports::new(&self.firefly_base_url, addressId),
                )
                .await
                {
                    log::error!("failed to process group message {:?}", err);
                }
            }
            if messages_len < LIMIT {
                break;
            }
        }

        if let Some(token) = self.callbacks.get_access_token().await {
            if let Err(err) = self.update_group_commits(&token, addressId).await {
                log::error!(
                    "[sync_group_messages] Failed to update group commits to server: {:?}",
                    err
                );
            } else {
                log::info!("[sync_group_messages] Successfully synced group cursors to server");
            }
        } else {
            log::warn!(
                "[sync_group_messages] Skipping update_group_commits, access token unavailable"
            );
        }

        Ok(())
    }

    /// Fetches and processes bundles for `ids`, keeping only entries for one of
    /// `allowed_usernames` (when given). Returns the address ids that were added.
    pub async fn get_and_process_pre_key_bundles_per_ids(
        &self,
        ids: &[u64],
        allowed_usernames: Option<&[&str]>,
        token: &str,
    ) -> anyhow::Result<Vec<u64>> {
        let mut url = String::with_capacity(256);

        url.push_str(&self.firefly_base_url);
        url.push_str("/user/preKeyBundles?ids=");

        write_url_comma_seperated(&mut url, ids.iter())?;

        let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let body = response.bytes().await?;

        let entries = deserialize_proto::<firefly::PreKeyBundleEntries>(&body)?.entries;

        self.process_pre_key_bundle_entries(entries, |entry| {
            ids.contains(&entry.address)
                && allowed_usernames.map_or(true, |names| names.iter().any(|n| *n == entry.username))
        })
        .await
    }

    async fn check_key_packages(
        &self,
        token: &str,
        addressId: u64,
        device_id: u8,
    ) -> anyhow::Result<()> {
        let firefly_mls_client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;
        let url = format!(
            "{}/group/keyPackages?address_id={}&device_id={}",
            self.firefly_base_url, addressId, device_id
        );
        let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let bytes = response.bytes().await?;
        let key_packages = deserialize_proto::<firefly::GroupKeyPackages<'_>>(&bytes)?;

        const MAX_KEY_PACKAGES_LIMIT: usize = 32;

        let received_key_packages_len = key_packages.packages.len();
        let mut ids_to_delete = Vec::with_capacity(received_key_packages_len);
        let current_signing_identity = firefly_mls_client.signing_identity();
        for package in key_packages.packages {
            let id = package.id;

            if let Ok(package_data) = self.self_group_key_packages_store.get(id).await {
                if package_data != package.package.as_ref() {
                    ids_to_delete.push(id);
                    continue;
                } else {
                    let message = MlsMessage::from_bytes(&package.package).ok();
                    let valid_identity = message
                        .as_ref()
                        .and_then(|x| {
                            x.as_key_package().map(|x| x.signing_identity() == &current_signing_identity)
                        })
                        .unwrap_or_default();
                    if !valid_identity {
                        ids_to_delete.push(id);
                        continue;
                    }

                    // Replaced well before its lifetime (a year) ends: a package nobody used for a
                    // year would otherwise make adding this device fail.
                    const KEY_PACKAGE_RENEW_BEFORE_SECS: u64 = 30 * 24 * 60 * 60;
                    let ends_at = firefly_core::FireflyMlsClient::key_package_lifetime_ends_at(&package.package).unwrap_or(0);
                    if ends_at < crate::utils::get_current_timestamp_seconds_since_epoch() + KEY_PACKAGE_RENEW_BEFORE_SECS {
                        log::info!("Key package id={} ends its lifetime at {}, replacing it", id, ends_at);
                        ids_to_delete.push(id);
                        continue;
                    }

                    let Ok(kp_ref) = firefly_core::FireflyMlsClient::key_package_reference(&package.package).await else {
                        log::warn!(
                            "Key package id={} could not be parsed for reference, marking for deletion",
                            id
                        );
                        ids_to_delete.push(id);
                        continue;
                    };
                    if !self.group_key_packages_store.contains(&kp_ref).await {
                        log::warn!(
                            "Key package id={} is missing private key in local storage, marking for deletion",
                            id
                        );
                        ids_to_delete.push(id);
                        continue;
                    }
                }
            } else {
                ids_to_delete.push(id);
                continue;
            }
        }

        if !ids_to_delete.is_empty() {
            let mut url = format!(
                "{}/group/keyPackages?address={}&device_id={}&ids=",
                self.firefly_base_url, addressId, device_id
            );
            write_url_comma_seperated(&mut url, ids_to_delete.iter())?;

            let response = HTTP_CLIENT.delete(url).bearer_auth(token).send().await?;
            if !response.status().is_success() {
                return Err(anyhow::anyhow!(
                    "unexpected status [{}] {}",
                    response.status(),
                    response.text().await?
                ));
            }

            self.self_group_key_packages_store.delete_many(&ids_to_delete).await?;
            log::info!("deleted key packages: {:?}", ids_to_delete);
        }

        log::info!(
            "MLS: received: {}, ids_to_delete: {}, max: {}",
            received_key_packages_len,
            ids_to_delete.len(),
            MAX_KEY_PACKAGES_LIMIT
        );
        let keys_remained = received_key_packages_len - ids_to_delete.len();
        let keys_to_generate = MAX_KEY_PACKAGES_LIMIT.saturating_sub(keys_remained);

        if keys_to_generate > 0 {
            let mut key_packages = firefly::GroupKeyPackages::default();
            for _ in 0..keys_to_generate {
                let id = (rng().next_u32() % 32000) as i32;
                let key_package = firefly_mls_client
                    .generate_key_package()
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?;
                self.self_group_key_packages_store
                    .set(id, &key_package)
                    .await?;
                key_packages.packages.push(firefly::GroupKeyPackage {
                    id,
                    package: key_package.into(),
                    address: addressId,
                    username: Default::default(),
                });
            }

            let body = serialize_proto(&key_packages)?;

            let url = format!(
                "{}/group/keyPackages?address={}&device_id={}",
                self.firefly_base_url, addressId, device_id
            );
            let response = HTTP_CLIENT
                .post(url)
                .bearer_auth(token)
                .body(body)
                .send()
                .await?;

            if !response.status().is_success() {
                return Err(anyhow::anyhow!(
                    "unexpected status [{}] {}",
                    response.status(),
                    response.text().await?
                ));
            }

            log::info!(
                "group key packages uploaded: {}",
                key_packages.packages.len()
            );
        }
        Ok(())
    }

    pub async fn replenish_key_packages(&self, count: usize) -> anyhow::Result<()> {
        if count == 0 {
            return Ok(());
        }
        let Some(token) = self.callbacks.get_access_token().await else {
            return Ok(());
        };
        let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        let device_id = self.get_device_id().await as u8;
        let firefly_mls_client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;

        replenish_key_packages_standalone(
            &self.firefly_base_url,
            &token,
            address_id,
            device_id,
            count,
            firefly_mls_client,
            &self.self_group_key_packages_store,
        ).await
    }

    async fn ensure_mls_client_initialized(&self) -> anyhow::Result<Arc<FfiMlsClient>> {
        let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        let address_id = if address_id == 0 {
            let identity = self
                .key_stores
                .store()
                .identity_store
                .get_full_identity_key_pair()
                .await?;

            if identity.id != 0 {
                self.addressId
                    .store(identity.id as u64, std::sync::atomic::Ordering::Relaxed);
                identity.id as u64
            } else {
                return Err(anyhow::anyhow!("addressId is not set"));
            }
        } else {
            address_id
        };

        let device_id = self
            .key_stores
            .store()
            .identity_store
            .get_full_identity_key_pair()
            .await?
            .device_id;

        let callbacks = self.callbacks.clone();
        let key_value_store = self.key_value_store.clone();
        let firefly_base_url = self.firefly_base_url.clone();
        let pool = self.pool.clone();

        self.firefly_mls_client
            .get_or_try_init(|| {
                Box::pin(async move {
                    Ok::<_, anyhow::Error>(Arc::new(
                        FfiMlsClient::initialize(
                            device_id,
                            address_id,
                            callbacks,
                            key_value_store,
                            firefly_base_url,
                            pool,
                        )
                        .await?,
                    ))
                })
            })
            .await
            .cloned()
    }

    async fn check_mls_setup(&self) -> anyhow::Result<()> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;

        let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        if address_id == 0 {
            return Err(anyhow::anyhow!("address_id is not set"));
        }

        let device_id = self
            .key_stores
            .store()
            .identity_store
            .get_full_identity_key_pair()
            .await?
            .device_id;

        self.ensure_mls_client_initialized().await?;

        if let Err(err) = self.renew_group_credential(&token, address_id, device_id).await {
            log::warn!("renewing the group credential failed: {err:#}");
        }

        self.check_key_packages(&token, address_id, device_id)
            .await?;

        let _ = self.join_groups(&token, address_id, device_id).await;
        let _ = self
            .request_group_re_adds(&token, address_id, device_id)
            .await;
        let _ = self
            .add_requested_re_add_group_members(&token, address_id, device_id)
            .await;

        let _ = self.update_group_commits(&token, address_id).await;
        if let Err(err) = self.process_pending_group_leaves(&token).await {
            log::warn!("could not process pending group leaves: {err}");
        }
        self.groups_synced_at.store(
            crate::utils::get_current_timestamp_millis_since_epoch(),
            std::sync::atomic::Ordering::Relaxed,
        );

        self.fully_initialized
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    async fn request_group_re_adds(
        &self,
        token: &str,
        addressId: u64,
        device_id: u8,
    ) -> anyhow::Result<()> {
        let url = format!("{}/groups", self.firefly_base_url);

        let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let bytes = response.bytes().await?;
        let groups = deserialize_proto::<firefly::Groups<'_>>(&bytes)?;

        let mut groupIds_to_be_requested_to_add = Vec::new();

        for group in groups.groups {
            if self.group_info_store.get(group.id).await.is_err() {
                groupIds_to_be_requested_to_add.push(group.id);
            }
        }

        if !groupIds_to_be_requested_to_add.is_empty() {
            let mut url = format!(
                "{}/group/reAdd?address={}&device_id={}&groupIds=",
                self.firefly_base_url, addressId, device_id
            );
            write_url_comma_seperated(&mut url, groupIds_to_be_requested_to_add.iter())?;

            let response = HTTP_CLIENT.post(url).bearer_auth(token).send().await?;
            if !response.status().is_success() {
                return Err(anyhow::anyhow!(
                    "unexpected status [{}] {}",
                    response.status(),
                    response.text().await?
                ));
            }
        }
        Ok(())
    }

    async fn add_requested_re_add_group_members(
        &self,
        token: &str,
        addressId: u64,
        _device_id: u8,
    ) -> anyhow::Result<()> {
        let groups = self.group_info_store.get_all().await?;

        if groups.is_empty() {
            return Ok(());
        }

        let mut url = format!(
            "{}/group/reAdds?address={}&groupIds=",
            self.firefly_base_url, addressId
        );

        write_url_comma_seperated(&mut url, groups.iter().map(|x| x.id))?;

        log::info!(
            "[add_requested_re_add_group_members] Querying reAdds: url={}, group_count={}",
            url,
            groups.len()
        );

        let response = HTTP_CLIENT.get(&url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            log::error!("[add_requested_re_add_group_members] Failed status [{}] {}", status, body);
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                status,
                body
            ));
        }

        let bytes = response.bytes().await?;
        let requests = deserialize_proto::<firefly::GroupReAddRequests<'_>>(&bytes)?;

        log::info!(
            "[add_requested_re_add_group_members] Received {} pending re-add/join requests",
            requests.requests.len()
        );

        let firefly_mls_client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;

        for request in requests.requests {
            log::info!(
                "[add_requested_re_add_group_members] Processing request: group={}, user={}, address={}",
                request.group_id,
                request.username,
                request.address_id
            );
            match self
                .re_add_member(token, firefly_mls_client, &request, addressId)
                .await
            {
                Ok(_) => {
                    log::info!("[add_requested_re_add_group_members] Successfully processed readd/join member: {:?}", request);
                }
                Err(err) => {
                    log::error!("[add_requested_re_add_group_members] Failed to process readd/join member {:?}: {:?}", request, err);
                }
            }
        }

        Ok(())
    }

    async fn re_add_member(
        &self,
        token: &str,
        firefly_mls_client: &FfiMlsClient,
        request: &firefly::GroupReAddRequest<'_>,
        addressId: u64,
    ) -> anyhow::Result<()> {
        let groupId = request.group_id;

        // If request is for our current device address, delete redundant reAdd request from server
        if request.address_id == addressId {
            log::info!(
                "[re_add_member] Request is for our own current address {}, deleting redundant request",
                addressId
            );
            let _ = HTTP_CLIENT
                .delete(format!(
                    "{}/group/reAdd?groupId={}&address={}&myAddress={}",
                    self.firefly_base_url, groupId, request.address_id, addressId,
                ))
                .bearer_auth(token)
                .send()
                .await;
            return Ok(());
        }

        log::info!("[re_add_member] Loading group {} for re-adding user {}", groupId, request.username);
        let group_info = self.group_info_store.get(groupId).await?;

        let group = firefly_mls_client
            .load_group(groupId, group_info.identifier.clone())
            .await?;

        if !authorize_server_re_add(&group, request, &self.firefly_base_url, Some(token), addressId)
            .await
            .is_allowed()
        {
            return Ok(());
        }

        let is_owner = group.is_owner().await.unwrap_or(false);
        if !is_owner {
            // Non-owners wait 1.5s to let the group owner prioritize handling the re-add
            crate::rt::sleep(std::time::Duration::from_millis(1500)).await;
        }

        let claim_res = HTTP_CLIENT
            .post(format!(
                "{}/group/reAdd/claim?groupId={}&address={}&myAddress={}",
                self.firefly_base_url, groupId, request.address_id, addressId,
            ))
            .bearer_auth(token)
            .send()
            .await?;

        if claim_res.status() == reqwest::StatusCode::CONFLICT {
            log::info!(
                "[re_add_member] Contention lost: request for {} (address {}) in group {} already claimed by another member",
                request.username, request.address_id, groupId
            );
            return Ok(());
        }

        log::info!("[re_add_member] Calling group.re_add_member for user {} (address {}) in group {}", request.username, request.address_id, groupId);
        let res = group
            .re_add_member(request.username.to_string(), request.address_id)
            .await;

        let id = match res {
            Ok(id) => id,
            Err(err) => {
                let err_str = err.to_string();
                if err_str.contains("don't have permission")
                    || err_str.contains("Committer can not remove themselves")
                {
                    log::warn!(
                        "[re_add_member] Skipping and deleting invalid/unauthorized reAdd request: {:?}",
                        err_str
                    );
                    let _ = HTTP_CLIENT
                        .delete(format!(
                            "{}/group/reAdd?groupId={}&address={}&myAddress={}",
                            self.firefly_base_url, groupId, request.address_id, addressId,
                        ))
                        .bearer_auth(token)
                        .send()
                        .await;
                    return Ok(());
                }
                return Err(err);
            }
        };

        group_snapshots::record_added_by_me(&self.key_value_store, groupId, &request.username).await;
        self.group_messages_store
            .update_cursor(id, groupId, group.epoch().await as u32)
            .await?;
        sync_group_members(&group, &self.key_value_store, &self.callbacks).await;

        if let Err(err) = self.re_encrypt_and_send_pinned_messages(groupId).await {
            log::warn!("Failed to re-encrypt pinned messages after re_add_member: {:?}", err);
        }

        log::info!("[re_add_member] Successfully committed re-add. Notifying server to delete reAdd request...");
        let response = HTTP_CLIENT
            .delete(format!(
                "{}/group/reAdd?groupId={}&address={}&myAddress={}",
                self.firefly_base_url, groupId, request.address_id, addressId,
            ))
            .bearer_auth(token)
            .send()
            .await?;

        log::info!(
            "[re_add_member] delete reAdd result: [{}] {}",
            response.status(),
            response.text().await.unwrap_or_default()
        );

        Ok(())
    }

    async fn join_groups(&self, token: &str, addressId: u64, device_id: u8) -> anyhow::Result<()> {
        let url = format!(
            "{}/group/invites?address={}&device_id={}",
            self.firefly_base_url, addressId, device_id
        );

        let response = HTTP_CLIENT.get(&url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let bytes = response.bytes().await?;
        let invites = deserialize_proto::<firefly::GroupInvites<'_>>(&bytes)?;

        for invite in invites.invites.iter() {
            match self.join_group(invite, token, addressId, device_id).await {
                Ok(group) => {
                    log::info!("joined group via invite: {:?}", invite);

                    self.group_messages_store
                        .update_cursor(invite.commitId, invite.groupId, group.epoch().await as u32)
                        .await?;
                }
                Err(err) => {
                    log::error!("failed to join group via invite: {:?}: {:?}", invite, err);
                }
            };
        }
        let joined_count = invites.invites.len();
        if joined_count > 0 {
            let _ = self.replenish_key_packages(joined_count).await;
        }

        {
            if !invites.invites.is_empty() {
                let mut url = format!(
                    "{}/group/invites?address={}&groupIds=",
                    self.firefly_base_url, addressId
                );
                write_url_comma_seperated(&mut url, invites.invites.iter().map(|x| x.groupId))?;
                let response = HTTP_CLIENT.delete(&url).bearer_auth(token).send().await?;
                if !response.status().is_success() {
                    return Err(anyhow::anyhow!(
                        "unexpected status [{}] {}",
                        response.status(),
                        response.text().await?
                    ));
                }

                log::info!("deleted invites: {}", url);
            }
        }

        Ok(())
    }

    pub async fn create_group(
        &self,
        name: String,
        description: String,
        settings: u32,
    ) -> anyhow::Result<GroupInfo> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;

        let group = client
            .create_group_with_settings(name.clone(),description.clone(),settings)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        self.group_info_store
            .set(
                group.group_id(),
                name.clone(),
                description,
                group
                    .group_identifier()
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?,
            )
            .await?;

        // The account's other devices belong in the group too. If this fails they ask for a
        // re-add when they list their groups (request_missing_group_re_adds), and this device
        // adds them then.
        if let Some(username) = client.username() {
            match group.add_own_devices(username).await {
                Ok(0) => {}
                Ok(commit_id) => {
                    self.group_messages_store
                        .update_cursor(commit_id, group.group_id(), group.epoch().await as u32)
                        .await?;
                }
                Err(err) => log::warn!("adding this account's other devices to group {} failed: {err:#}", group.group_id()),
            }
        }

        return self.group_info_store.get(group.group_id()).await;
    }

    /// Creates a private channel in `parent_group_id` (owner only; see `private_channels`):
    /// the group behind it first, then the channel in the parent, then the members. A failure
    /// to add the channel to the parent deletes the new group again. `channel_kind` is 1 (text)
    /// or 2 (voice). Members that can't be added yet are returned; the owner can retry them.
    pub async fn create_private_channel(
        &self,
        parent_group_id: u64,
        name: String,
        channel_kind: u32,
        members: Vec<String>,
    ) -> anyhow::Result<FfiPrivateChannel> {
        use firefly_core::config::{PRIVATE_CHANNEL_ADDED_ROLE_ID, PRIVATE_CHANNEL_FLAG, UserPermission};
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;
        let me = client.username().context("user not authenticated")?;
        let parent_info = self.group_info_store.get(parent_group_id).await?;
        let parent = client
            .load_group(parent_group_id, parent_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        if !parent.is_owner().await? {
            anyhow::bail!("only the group owner can create private channels");
        }
        let kind = channel_kind & !PRIVATE_CHANNEL_FLAG;
        let channel_type = u8::try_from(kind | PRIVATE_CHANNEL_FLAG).context("invalid channel kind")?;
        let parent_extension = parent.extension().await?;
        let parent_extension = deserialize_proto::<firefly::FireflyGroupExtension>(&parent_extension)?;
        let channel_id = parent_extension.channels.iter().map(|c| c.id).max().unwrap_or(0) + 1;

        let child = client
            .create_private_channel_group(name.clone(), parent_group_id, channel_id, kind)
            .await?;
        let child_id = child.group_id();
        self.group_info_store
            .set(child_id, name.clone(), String::new(), child.group_identifier().await?)
            .await?;
        let link = crate::private_channels::PrivateChannelLink { parent_group_id, channel_id };
        crate::private_channels::record_links(&self.key_value_store, [(child_id, link)]).await?;

        // No one is in by default (NullPermission): SeeMessage granted to a role in this channel
        // brings that role's members in.
        match parent
            .update_channel(channel_id, false, name, channel_type, UserPermission::NullPermission as u32)
            .await
        {
            Ok(commit_id) => {
                self.group_messages_store
                    .update_cursor(commit_id, parent_group_id, parent.epoch().await as u32)
                    .await?;
            }
            Err(err) => {
                log::error!("private channel {child_id}: adding it to group {parent_group_id} failed: {err:#}");
                if let Err(delete_err) = self.delete_group(child_id).await {
                    log::warn!("deleting the group of the failed private channel {child_id} failed: {delete_err:#}");
                }
                let _ = crate::private_channels::forget_link(&self.key_value_store, child_id).await;
                return Err(err);
            }
        }
        self.callbacks.on_group_updated(parent_group_id).await;

        match child.add_own_devices(me.clone()).await {
            Ok(0) => {}
            Ok(commit_id) => {
                self.group_messages_store
                    .update_cursor(commit_id, child_id, child.epoch().await as u32)
                    .await?;
            }
            Err(err) => log::warn!("adding this account's other devices to private channel {child_id} failed: {err:#}"),
        }

        let mut failed_members = Vec::new();
        let mut wanted: Vec<String> = members.into_iter().filter(|m| *m != me).collect();
        wanted.sort();
        wanted.dedup();
        for username in wanted {
            match child.add_member(username.clone(), PRIVATE_CHANNEL_ADDED_ROLE_ID).await {
                Ok(commit_id) => {
                    group_snapshots::record_added_by_me(&self.key_value_store, child_id, &username).await;
                    self.group_messages_store
                        .update_cursor(commit_id, child_id, child.epoch().await as u32)
                        .await?;
                }
                Err(err) => {
                    log::warn!("private channel {child_id}: adding {username} failed: {err:#}");
                    failed_members.push(username);
                }
            }
        }
        sync_group_members(&child, &self.key_value_store, &self.callbacks).await;
        self.callbacks.on_group_updated(child_id).await;

        Ok(FfiPrivateChannel { group_id: child_id, channel_id, failed_members })
    }

    /// Deletes the private channel `channel_id` of `parent_group_id` (owner only): the channel
    /// from the parent, then its group with all its messages.
    pub async fn delete_private_channel(&self, parent_group_id: u64, channel_id: u32) -> anyhow::Result<()> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;
        let parent_info = self.group_info_store.get(parent_group_id).await?;
        let parent = client
            .load_group(parent_group_id, parent_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        if !parent.is_owner().await? {
            anyhow::bail!("only the group owner can delete private channels");
        }
        let child_id = crate::private_channels::children_of(&self.key_value_store, parent_group_id)
            .await
            .into_iter()
            .find(|(_, channel)| *channel == channel_id)
            .map(|(child, _)| child);

        let commit_id = parent
            .update_channel(channel_id, true, String::new(), 0, 0)
            .await?;
        self.group_messages_store
            .update_cursor(commit_id, parent_group_id, parent.epoch().await as u32)
            .await?;
        self.callbacks.on_group_updated(parent_group_id).await;

        if let Some(child_id) = child_id {
            self.delete_group(child_id).await?;
            crate::private_channels::forget_link(&self.key_value_store, child_id).await?;
        }
        Ok(())
    }

    /// Refuses changes to who is in a private channel's group unless this user owns it (the
    /// owner of its parent). The server refuses them too; this gives a clear error first.
    async fn ensure_private_channel_owner(&self, group: &FfiMlsGroup) -> anyhow::Result<()> {
        if crate::private_channels::link_of(&self.key_value_store, group.group_id()).await.is_some()
            && !group.is_owner().await?
        {
            anyhow::bail!("only the group owner can change who is in a private channel");
        }
        Ok(())
    }

    /// After this device changed `parent_group_id`: brings its private channels in line (owner
    /// only, see `reconcile_private_channels`).
    async fn reconcile_private_channels_of(&self, parent_group_id: u64) {
        let Some(client) = self.firefly_mls_client.get() else {
            return;
        };
        let Ok(info) = self.group_info_store.get(parent_group_id).await else {
            return;
        };
        let Ok(parent) = client.load_group(parent_group_id, info.identifier).await else {
            return;
        };
        reconcile_private_channels(
            &parent,
            client,
            &self.group_info_store,
            &self.group_messages_store,
            &self.key_value_store,
            &self.callbacks,
        )
        .await;
    }

    /// Asks the server to have this device re-added to the groups it is missing: groups of its
    /// account it has no state for (the server lists them, e.g. one created on another device of
    /// the account). The server passes the request on to the group's online members, and the
    /// others pick it up when they connect. Called whenever the group list is fetched, at most
    /// every few minutes per group, so a device doesn't need a restart to ask.
    /// The groups this device has an invite (a welcome) waiting for. Empty when it can't tell.
    async fn pending_invite_group_ids(&self) -> Vec<u64> {
        let Some(token) = self.callbacks.get_access_token().await else {
            return Vec::new();
        };
        let url = format!(
            "{}/group/invites?address={}",
            self.firefly_base_url,
            self.addressId.load(std::sync::atomic::Ordering::Relaxed)
        );
        let Ok(response) = HTTP_CLIENT.get(&url).bearer_auth(&token).send().await else {
            return Vec::new();
        };
        if !response.status().is_success() {
            return Vec::new();
        }
        let Ok(bytes) = response.bytes().await else {
            return Vec::new();
        };
        deserialize_proto::<firefly::GroupInvites<'_>>(&bytes)
            .map(|invites| invites.invites.iter().map(|invite| invite.groupId).collect())
            .unwrap_or_default()
    }

    async fn request_missing_group_re_adds(&self, group_ids: Vec<u64>) {
        const INTERVAL_MS: u64 = 5 * 60_000;
        // Until setup has joined the groups this device was invited to, a group it is about to
        // join looks missing. Asking for a re-add then gets it removed and added again by a
        // member, which strands the join from the first invite on an old epoch.
        if self.groups_synced_at.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        // Likewise for an invite that arrived since (a member just added this device).
        let invited = self.pending_invite_group_ids().await;
        let group_ids: Vec<u64> = group_ids.into_iter().filter(|id| !invited.contains(id)).collect();
        let now = crate::utils::get_current_timestamp_millis_since_epoch();
        let due: Vec<u64> = {
            let mut requested = self.re_adds_requested_at.lock().unwrap();
            requested.retain(|id, _| group_ids.contains(id));
            let due: Vec<u64> = group_ids
                .into_iter()
                .filter(|id| requested.get(id).is_none_or(|at| now.saturating_sub(*at) >= INTERVAL_MS))
                .collect();
            for id in &due {
                requested.insert(*id, now);
            }
            due
        };
        if due.is_empty() {
            return;
        }
        log::info!("asking to be re-added to groups this device is missing: {:?}", due);
        // One at a time: the server refuses the whole list over one group the account is no
        // longer in.
        for group_id in due {
            if let Err(err) = self.request_re_add(vec![group_id]).await {
                log::warn!("asking to be re-added to group {group_id} failed: {err:#}");
            }
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.fully_initialized
            .load(std::sync::atomic::Ordering::Relaxed)
            && self
                .connection
                .try_read()
                .map(|g| g.is_some())
                .unwrap_or(false)
    }

    pub async fn upload_group_message(
        &self,
        groupId: u64,
        message: firefly::GroupMessageInner<'_>,
        _epoch: u32,
    ) -> anyhow::Result<u64> {
        let firefly_mls_client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;

        let group_info = self.group_info_store.get(groupId).await?;
        let mut payload = serialize_proto(&message)?.to_vec();
        // The hash goes to the server in the clear, so the plaintext it covers must not be
        // guessable ("ok", "yes"): a random salt, as field 15 that every reader skips (direct
        // messages have UserMessageInner.nonce for this).
        payload.push(GROUP_MESSAGE_SALT_TAG);
        payload.extend_from_slice(&rng().next_u64().to_le_bytes());
        let payload = Bytes::from(payload);
        // Members check what they decrypt against it, and the server checks reports against it.
        let hash_value = firefly_protos::message_hash(&payload);

        let mut stale_epoch_retries = 0;
        let uploaded_group_message = loop {
            let group = firefly_mls_client
                .load_group(groupId, group_info.identifier.clone())
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let encrypted = group
                .encrypt(payload.to_vec())
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            if let Err(err) = group.save().await {
                log::warn!("Failed to save group state after encrypt: {:?}", err);
            }

            let current_epoch = group.epoch().await as u32;
            let group_message = firefly::GroupMessage {
                id: 0,
                groupId,
                message: encrypted.into(),
                epoch: current_epoch,
                hashValue: hash_value,
            };

            let bytes = self
                .request(firefly::Request {
                    id: 0,
                    payload: firefly::mod_Request::OneOfpayload::uploadGroupMessage(group_message),
                })
                .await?;
            let response = deserialize_proto::<firefly::Response<'_>>(&bytes)?;

            if let Some(err) = response.error {
                // A commit landed after this message was encrypted (servers since firefly-mls
                // 0.2.8 refuse it, as members would): catch up and encrypt it again.
                if err.errorCode == 409 && stale_epoch_retries < STALE_EPOCH_RETRIES {
                    stale_epoch_retries += 1;
                    log::info!(
                        "group {} moved past epoch {} while sending; resending once caught up",
                        groupId,
                        current_epoch
                    );
                    self.wait_for_group_epoch_past(groupId, &group_info.identifier, current_epoch)
                        .await;
                    continue;
                }
                return Err(anyhow::anyhow!(
                    "unexpected response: [{}] {:?}",
                    err.errorCode,
                    err.error
                ));
            }

            let firefly::mod_Response::OneOfbody::groupMessageUploaded(uploaded_group_message) =
                response.body
            else {
                return Err(anyhow::anyhow!("unexpected response: {:?}", response));
            };
            break firefly::GroupMessage {
                id: uploaded_group_message.id,
                groupId,
                message: Default::default(),
                epoch: uploaded_group_message.epoch,
                hashValue: hash_value,
            };
        };

        let claims = get_claims_from_token(
            &self
                .callbacks
                .get_access_token()
                .await
                .context("token not found")?,
        )?;

        let effective_type = message.message_type
            | match &message.message {
                firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(p) => p.message_type,
                _ => 0,
            };

        self.group_messages_store
            .add(
                uploaded_group_message.id,
                groupId,
                message.channelId,
                uploaded_group_message.epoch,
                &claims.uname,
                &payload,
                effective_type,
            )
            .await?;

        if effective_type & firefly_protos::MESSAGE_TYPE_HIDDEN == 0 {
            self.callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal{group_id:groupId,signal_type:6,request_id:0,chunk_id:0,username:self.callbacks.name().to_string()}).await;
        }
        Ok(uploaded_group_message.id)
    }

    /// Waits until this device has applied the group's commits after `epoch`, or gives up after
    /// `STALE_EPOCH_WAIT` (the resend then finds out whether it caught up).
    async fn wait_for_group_epoch_past(&self, group_id: u64, identifier: &[u8], epoch: u32) {
        let Some(firefly_mls_client) = self.firefly_mls_client.get() else { return };
        const STEP: Duration = Duration::from_millis(100);
        for _ in 0..(STALE_EPOCH_WAIT.as_millis() / STEP.as_millis()) {
            if let Ok(group) = firefly_mls_client.load_group(group_id, identifier.to_vec()).await {
                if group.epoch().await as u32 > epoch {
                    return;
                }
            }
            crate::rt::sleep(STEP).await;
        }
    }

    pub async fn set_group_message_pin(&self, group_id:u64, message_id:u64, pinned:bool)->anyhow::Result<()> {
        let result=self.set_snapshot_pin(group_id,message_id,pinned).await;
        if result.is_err() {self.callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal{group_id,signal_type:8,request_id:0,chunk_id:0,username:self.callbacks.name().to_string()}).await;}
        result
    }

    // Retained FFI name for existing callers; no original messages are resent.
    /// Hands a newly added device the group's pinned messages. Older messages and the recent
    /// tail are only handed over when the device asks for them (see `fulfill_group_history`).
    pub async fn re_encrypt_and_send_pinned_messages(&self, group_id:u64)->anyhow::Result<()> {
        self.share_join_pins(group_id).await
    }

    pub async fn encrypt_and_send_group_with_type(
        &self,
        group_id: u64,
        payload: Vec<u8>,
        message_type: u32,
    ) -> anyhow::Result<u64> {
        let mut message = deserialize_proto::<firefly::GroupMessageInner<'_>>(&payload)?;
        let pin=(message.message_type | message_type) & firefly_protos::MESSAGE_TYPE_PINNED != 0;
        message.message_type=(message.message_type | message_type) & !firefly_protos::MESSAGE_TYPE_PINNED;
        if let firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(ref mut p) = message.message {
            p.message_type=(p.message_type | message_type) & !firefly_protos::MESSAGE_TYPE_PINNED;
        }
        let id=self.upload_group_message(group_id, message, 0).await?;
        if pin {self.set_group_message_pin(group_id,id,true).await?;}
        Ok(id)
    }

    pub async fn encrypt_and_send_group_pinned(
        &self,
        group_id: u64,
        payload: Vec<u8>,
    ) -> anyhow::Result<u64> {
        self.encrypt_and_send_group_with_type(group_id, payload, firefly_protos::MESSAGE_TYPE_PINNED).await
    }

    pub fn group_message_store(&self) -> GroupMessagesStore {
        self.group_messages_store.with_read_access(self.firefly_mls_client.clone(), self.group_info_store.clone())
    }

    pub fn messages_store(&self) -> MessagesStore {
        self.messages_store.clone()
    }

    pub async fn search_messages(
        &self,
        query: &str,
        scope: SearchScope,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<SearchResultItem>> {
        let engine = SearchEngine::with_group_messages_store(
            self.pool.clone(),
            self.group_message_store(),
        );
        engine.search(query, &scope, limit, offset).await
    }

    pub async fn search_user_messages(
        &self,
        query: &str,
        other: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<SearchResultItem>> {
        self.search_messages(
            query,
            SearchScope::User {
                other: other.map(|s| s.to_string()),
            },
            limit,
            offset,
        )
        .await
    }

    pub async fn search_group_messages(
        &self,
        query: &str,
        group_id: Option<u64>,
        channel_id: Option<u32>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<SearchResultItem>> {
        self.search_messages(
            query,
            SearchScope::Group {
                group_id,
                channel_id,
            },
            limit,
            offset,
        )
        .await
    }

    pub fn favourite_messages_store(&self) -> FavouriteMessagesStore {
        self.favourite_messages_store
            .with_read_access(self.firefly_mls_client.clone(), self.group_info_store.clone())
    }

    pub fn favorite_messages_store(&self) -> FavouriteMessagesStore {
        self.favourite_messages_store()
    }

    pub async fn add_favourite(&self, favourite: FavouriteMessage) -> anyhow::Result<u64> {
        self.favourite_messages_store().add(favourite).await
    }

    pub async fn favourite_user_message(
        &self,
        message: &UserMessage,
        custom_text: Option<String>,
    ) -> anyhow::Result<u64> {
        self.favourite_messages_store()
            .add_user_message(message, custom_text)
            .await
    }

    pub async fn favourite_group_message(
        &self,
        message: &crate::db::group_messages::GroupMessage,
        custom_text: Option<String>,
    ) -> anyhow::Result<u64> {
        self.favourite_messages_store()
            .add_group_message(message, custom_text)
            .await
    }

    pub async fn remove_user_favourite(
        &self,
        other: &str,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.favourite_messages_store()
            .remove_user_favourite(other, message_id)
            .await
    }

    pub async fn remove_group_favourite(
        &self,
        group_id: u64,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.favourite_messages_store()
            .remove_group_favourite(group_id, message_id)
            .await
    }

    pub async fn remove_favourite_by_id(&self, favourite_id: u64) -> anyhow::Result<bool> {
        self.favourite_messages_store()
            .remove_by_id(favourite_id)
            .await
    }

    pub async fn is_user_favourite(
        &self,
        other: &str,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.favourite_messages_store()
            .is_user_favourite(other, message_id)
            .await
    }

    pub async fn is_group_favourite(
        &self,
        group_id: u64,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.favourite_messages_store()
            .is_group_favourite(group_id, message_id)
            .await
    }

    pub async fn get_favourites(
        &self,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.favourite_messages_store().get_all(limit, offset).await
    }

    pub async fn get_user_favourites(
        &self,
        other: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.favourite_messages_store()
            .get_user_favourites(other, limit, offset)
            .await
    }

    pub async fn get_group_favourites(
        &self,
        group_id: Option<u64>,
        channel_id: Option<u32>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.favourite_messages_store()
            .get_group_favourites(group_id, channel_id, limit, offset)
            .await
    }

    async fn join_group(
        &self,
        invite: &firefly::GroupInvite<'_>,
        token: &str,
        addressId: u64,
        _device_id: u8,
    ) -> anyhow::Result<Arc<FfiMlsGroup>> {
        let groupId = invite.groupId;

        let firefly_mls_client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is not initialized")?;
        let group = join_group_bound(
            firefly_mls_client,
            &self.group_info_store,
            &self.key_value_store,
            groupId,
            invite.welcomeMessage.to_vec(),
        )
        .await?;

        log::info!("joined group: {}", invite.groupId);
        group.save().await.map_err(|e| anyhow::anyhow!(e))?;
        forget_applied_commit(&self.key_value_store, groupId).await;

        let url = format!("{}/group?id={}", self.firefly_base_url, groupId);
        let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let bytes = response.bytes().await?;
        let group_info = deserialize_proto::<firefly::Group<'_>>(&bytes)?;

        self.group_info_store
            .set(
                groupId,
                group_info.name.to_string(),
                group_info.description.to_string(),
                group
                    .group_identifier()
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?,
            )
            .await?;

        let url = format!(
            "{}/group/member?groupId={}&address={}",
            self.firefly_base_url, groupId, addressId
        );

        let mut last_message_seen = self
            .group_messages_store
            .get_last_message_of_group(groupId)
            .await
            .map(|last_message| last_message.id)
            .unwrap_or(0);
        if last_message_seen == 0 {
            last_message_seen = invite.commitId;
        }
        let update = firefly::GroupMemberUpdate {
            group_id: groupId,
            last_epoch: group.epoch().await as u32,
            last_message_seen,
        };
        let response = HTTP_CLIENT
            .post(url)
            .bearer_auth(token)
            .body(serialize_proto(&update)?)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        sync_group_members(&group, &self.key_value_store, &self.callbacks).await;
        self.callbacks.on_group_joined(groupId).await;

        Ok(group)
    }

    /// Whether the user removed this device (best effort: unknown counts as not revoked).
    async fn is_device_revoked(&self) -> bool {
        let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        if address_id == 0 {
            return false;
        }
        let Some(token) = self.callbacks.get_access_token().await else {
            return false;
        };
        match HTTP_CLIENT
            .get(format!("{}/user/device?id={}", self.firefly_base_url, address_id))
            .bearer_auth(token)
            .send()
            .await
        {
            Ok(response) => response.status() == reqwest::StatusCode::GONE,
            Err(_) => false,
        }
    }

    /// Stops the client and forgets its registration, so a later sign-in on this device registers
    /// a new device instead of reviving the removed one, then lets the app sign out.
    async fn on_device_revoked(&self) {
        log::warn!("this device was removed from the account, stopping");
        self.stop_reconnecting.store(true, std::sync::atomic::Ordering::Relaxed);
        self.addressId.store(0, std::sync::atomic::Ordering::Relaxed);
        self.connection.write().await.take();
        let identity = &self.key_stores.store().identity_store;
        match identity.get_full_identity_key_pair().await {
            Ok(row) => {
                if let Err(err) = identity.update_registration_for_keypair(0, &row.username, row.device_id).await {
                    log::error!("failed to forget the revoked registration: {:?}", err);
                }
            }
            Err(err) => log::error!("failed to read the identity to forget: {:?}", err),
        }
        self.callbacks.on_device_revoked().await;
    }

    pub async fn check_setup(&self) -> anyhow::Result<()> {
        if self
            .fully_initialized
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            log::info!("check_setup: already fully initialized, skipping setup requests");
            return Ok(());
        }

        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;

        {
            let fcm_token = self
                .key_value_store
                .get(KEY_FCM_TOKEN)
                .await
                .unwrap_or_default();
            log::info!("fcm token: {}", KEY_FCM_TOKEN);

            let identity = self
                .key_stores
                .store()
                .identity_store
                .get_full_identity_key_pair()
                .await?;
            let address = firefly::Address {
                id: identity.id as u64,
                username: get_claims_from_token(&token)?.uname.into(),
                deviceId: if identity.id == 0 {
                    0
                } else {
                    identity.device_id as u32
                },
                fcmToken: fcm_token.into(),
                name: self.device_name.read().unwrap().clone().into(),
                ..Default::default()
            };

            log::info!("address to upload {:?}", address);

            // A device registering for the first time trusts the account's other devices only
            // provisionally (see `own_device_trust`); an existing one upgrading trusts them.
            if identity.id == 0
                && self
                    .key_value_store
                    .get(crate::db::own_devices::KEY_SERVER_BOOTSTRAPPED)
                    .await
                    .unwrap_or_default()
                    .is_empty()
            {
                self.key_value_store.set(own_device_trust::KEY_FRESH_DEVICE, "1").await?;
            }

            self.addressId
                .store(identity.id as u64, std::sync::atomic::Ordering::Relaxed);

            // Web devices expire sooner on the server (private windows, shared computers).
            // `limit=wait`: past the device limit the server refuses this device (409, with the
            // devices) instead of signing one out; it waits for the user to remove one.
            let platform = if cfg!(target_arch = "wasm32") { "web" } else { "native" };
            let response = HTTP_CLIENT
                .post(format!("{}/user/device?platform={platform}&limit=wait", self.firefly_base_url))
                .body(serialize_proto(&address)?)
                .bearer_auth(&token)
                .send()
                .await?;

            if response.status() == reqwest::StatusCode::GONE {
                return Err(DeviceRevoked.into());
            }
            if response.status() == reqwest::StatusCode::CONFLICT {
                let body = response.bytes().await?;
                let devices = deserialize_proto::<firefly::Addresses>(&body)
                    .context("unexpected device limit response")?
                    .addresses
                    .iter()
                    .map(RegisteredDevice::from_address)
                    .collect();
                return Err(DeviceLimitReached { devices }.into());
            }
            if !response.status().is_success() {
                return Err(anyhow::anyhow!(
                    "unexpected status [{}]: {}",
                    response.status(),
                    response.text().await?
                ));
            }

            let body = response.bytes().await?;
            let address = deserialize_proto::<firefly::Address>(&body)?;

            self.addressId
                .store(address.id, std::sync::atomic::Ordering::Relaxed);

            let assigned_device_id = u8::try_from(address.deviceId)
                .context("server returned a device ID outside the supported range")?;
            DeviceId::new(assigned_device_id)?;

            self.key_stores
                .store()
                .identity_store
                .update_registration_for_keypair(
                    address.id as i64,
                    &address.username,
                    assigned_device_id,
                )
                .await?;

            self.update_pre_key_bundles(&token).await?;

            // Before any message is read: devices that already exist are trusted.
            if let Err(err) = self.bootstrap_own_device_trust(&token).await {
                log::warn!("could not list the account's devices to trust: {err:#}");
            }
        }

        {
            self.check_mls_setup().await?;
        }

        Ok(())
    }

    async fn update_pre_key_bundles(&self, token: &str) -> anyhow::Result<()> {
        let _registration_id = self
            .key_stores
            .store()
            .identity_store
            .get_local_registration_id()
            .await?;
        let claims = get_claims_from_token(token)?;
        let username = claims.uname.clone();

        let addressId = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        if addressId == 0 {
            return Err(anyhow::anyhow!("addressId is 0"));
        }
        let url = format!(
            "{}/user/preKeyBundles?id={}&onlyIds=true",
            self.firefly_base_url, addressId
        );
        let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "failed to get preKeyBundles: [{}] {}",
                response.status().as_u16(),
                response.text().await?
            ));
        }
        let bytes = response.bytes().await?;
        let bundles = deserialize_proto::<firefly::PreKeyBundleEntries<'_>>(&bytes)?;

        let mut key_ids_to_delete = Vec::<u32>::new();

        let bundles_length = bundles.entries.len();

        log::info!("received {} key bundles", bundles_length);
        for bundle in bundles.entries {
            let bundle_id = bundle.id;
            if self
                .key_stores
                .store()
                .prekey_store
                .get_pre_key(PreKeyId::from(bundle_id))
                .await
                .is_err()
            {
                key_ids_to_delete.push(bundle_id);
            }
        }

        if !key_ids_to_delete.is_empty() {
            let mut url = String::with_capacity(256);

            use std::fmt::Write;
            write!(
                &mut url,
                "{}/user/preKeyBundles?addressId={}&ids=",
                self.firefly_base_url, addressId
            )
            .unwrap();

            write_url_comma_seperated(&mut url, key_ids_to_delete.iter())?;

            log::info!("Deleting preKeyBundles via {}", url);
            let response = HTTP_CLIENT.delete(&url).bearer_auth(token).send().await?;

            if response.status().is_success() {
                log::info!("deleted preKeyBundles via {}", url);
            } else {
                return Err(anyhow::anyhow!(
                    "failed to delete preKeyBundles: [{}] {}",
                    response.status().as_u16(),
                    response.text().await?
                ));
            }
        }

        const MAX_KEYS_LIMIT: usize = 32;

        let keys_remaining = bundles_length - key_ids_to_delete.len();

        if keys_remaining < MAX_KEYS_LIMIT {
            let keys_to_create = MAX_KEYS_LIMIT - keys_remaining;

            log::info!("creating {} number of key bundles", keys_to_create);

            let mut bundles = firefly::PreKeyBundleEntries::default();
            for _ in 0..keys_to_create {
                let pre_key_bundle = self
                    .key_stores
                    .generate_prekey_bundle()
                    .await
                    .map_err(|err| anyhow::anyhow!(err))?;
                let device_id = pre_key_bundle.device_id;
                let pre_key: firefly::PreKeyBundle = pre_key_bundle.into();

                bundles.entries.push(firefly::PreKeyBundleEntry {
                    id: pre_key.preKeyId,
                    address: addressId,
                    bundle: Some(pre_key),
                    username: username.to_string().into(),
                    device_id: device_id as u32,
                });
            }
            let url = format!("{}/user/preKeyBundles", self.firefly_base_url);
            let response = HTTP_CLIENT
                .post(url)
                .bearer_auth(token)
                .body(serialize_proto(&bundles)?)
                .send()
                .await?;

            if response.status().is_success() {
                log::info!("created and uploaded preKeyBundles {} keys", keys_to_create);
            } else {
                return Err(anyhow::anyhow!(
                    "failed to create preKeyBundle: [{}] {}",
                    response.status().as_u16(),
                    response.text().await?
                ));
            }
        }

        Ok(())
    }

    pub async fn update_group_commits(&self, token: &str, addressId: u64) -> anyhow::Result<()> {
        let firefly_mls_client = self.firefly_mls_client.get().context("mls client uninit")?;
        let mut group_commit_syncs = firefly::GroupMemberUpdates::default();

        for info in self.group_info_store.get_all().await? {
            let group = firefly_mls_client
                .load_group(info.id, info.identifier)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            let epoch = group.epoch().await;

            let last_message_seen = match self
                .group_messages_store
                .get_last_message_of_group(info.id)
                .await
            {
                Ok(message) => message.id,
                Err(_) => 0,
            };

            group_commit_syncs.updates.push(firefly::GroupMemberUpdate {
                group_id: info.id,
                last_message_seen,
                last_epoch: epoch as u32,
            });
        }

        if group_commit_syncs.updates.is_empty() {
            return Ok(());
        }

        let response = HTTP_CLIENT
            .post(format!(
                "{}/group/syncUpdate?address={}",
                self.firefly_base_url, addressId
            ))
            .bearer_auth(token)
            .body(serialize_proto(&group_commit_syncs)?)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "failed to sync group updates: [{}] {}",
                response.status().as_u16(),
                response.text().await?
            ));
        }
        log::info!("update group members sync");

        Ok(())
    }

    pub async fn upload_fcm_token(&self, token: Option<String>) -> anyhow::Result<()> {
        let _token = match token {
            Some(val) => {
                let current_token = self
                    .key_value_store
                    .get(KEY_FCM_TOKEN)
                    .await
                    .unwrap_or_default();
                if current_token != val {
                    log::info!(
                        "FCM token changed, resetting fully_initialized to false to force setup update"
                    );
                    self.fully_initialized
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
                self.key_value_store.set(KEY_FCM_TOKEN, &val).await?;

                val
            }
            None => {
                
                self.key_value_store.get(KEY_FCM_TOKEN).await?
            }
        };

        Ok(())
    }

    pub async fn get_conversations(&self, token: &str) -> anyhow::Result<Vec<FfiConversation>> {
        let url = format!("{}/user/conversations", self.firefly_base_url);

        let claims = get_claims_from_token(token)?;

        let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status: [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let body = response.bytes().await?;

        let conversations = deserialize_proto::<firefly::Conversations>(&body)?;

        let mut records = Vec::new();

        for conversation in conversations.conversations {
            let other = if conversation.user1 == claims.uname {
                conversation.user2
            } else {
                conversation.user1
            };

            let settings = conversation.settings;

            self.key_stores
                .store()
                .conversation_store
                .set_conversation(&other, ConversationSettings::new(settings))
                .await?;

            records.push(FfiConversation {
                other: other.to_string(),
                settings,
            });
        }

        Ok(records)
    }

    pub async fn get_mls_group(&self, group_id: u64) -> anyhow::Result<Arc<FfiMlsGroup>> {
        let client = self.ensure_mls_client_initialized().await?;
        let group_info = self.group_info_store.get(group_id).await?;
        client
            .load_group(group_id, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))
    }

    /// Remembers the last group list the server returned (see `local_group_infos`).
    async fn cache_group_infos(&self, groups: &[FfiGroupInfo]) -> anyhow::Result<()> {
        let cached: Vec<CachedGroupInfo> = groups
            .iter()
            .map(|g| CachedGroupInfo {
                id: g.id,
                name: g.name.clone(),
                description: g.description.clone(),
                pending: g.pending,
                owner: g.owner.clone(),
                parent_group_id: g.parent_group_id,
                parent_channel_id: g.parent_channel_id,
            })
            .collect();
        self.key_value_store
            .set(GROUP_INFOS_CACHE_KEY, &serde_json::to_string(&cached)?)
            .await
    }

    /// The group list without the server: the last list the server returned, plus groups joined
    /// since (their local state is the source of truth for membership).
    async fn local_group_infos(&self) -> anyhow::Result<Vec<FfiGroupInfo>> {
        let local_groups = self.group_info_store.get_all().await?;
        let cached: Vec<CachedGroupInfo> = match self.key_value_store.get(GROUP_INFOS_CACHE_KEY).await {
            Ok(json) => serde_json::from_str(&json).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let local_ids: std::collections::HashSet<u64> = local_groups.iter().map(|g| g.id).collect();
        // Private channels joined since the last list are known from their invites.
        let links = crate::private_channels::links(&self.key_value_store).await;

        let me = self.callbacks.name().to_string();
        let mut result: Vec<FfiGroupInfo> = cached
            .into_iter()
            // Same rule as the server list: groups left since then (local state gone) drop out.
            .filter(|g| local_ids.contains(&g.id) || g.pending || g.owner == me)
            .map(|g| FfiGroupInfo {
                has_local_state: local_ids.contains(&g.id),
                id: g.id,
                name: g.name,
                description: g.description,
                pending: g.pending,
                owner: g.owner,
                parent_group_id: g.parent_group_id,
                parent_channel_id: g.parent_channel_id,
            })
            .collect();
        for group in local_groups {
            if let Some(existing) = result.iter_mut().find(|g| g.id == group.id) {
                // Renames are applied to local state as they arrive.
                existing.name = group.name;
                existing.description = group.description;
            } else {
                let link = links.get(&group.id);
                result.push(FfiGroupInfo {
                    id: group.id,
                    name: group.name,
                    description: group.description,
                    pending: false,
                    owner: String::new(),
                    has_local_state: true,
                    parent_group_id: link.map(|l| l.parent_group_id).unwrap_or(0),
                    parent_channel_id: link.map(|l| l.channel_id).unwrap_or(0),
                });
            }
        }
        Ok(result)
    }

    pub async fn get_group_extension(&self, groupId: u64) -> anyhow::Result<Vec<u8>> {
        let client = self.ensure_mls_client_initialized().await?;

        let group_info = self.group_info_store.get(groupId).await?;

        let group = client
            .load_group(groupId, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        group.extension().await.map_err(|e| anyhow::anyhow!(e))
    }

    pub async fn export_group_meeting_key(&self, groupId: u64) -> anyhow::Result<Vec<u8>> {
        let client = self.ensure_mls_client_initialized().await?;

        let group_info = self.group_info_store.get(groupId).await?;

        let group = client
            .load_group(groupId, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        group.export_secret("meeting-e2ee-v1", &[], 32).await
    }

    pub async fn update_group_users(
        &self,
        groupId: u64,
        users: Vec<crate::group::UpdateUserProposalFfi>,
    ) -> anyhow::Result<u64> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is unitialized")?;

        let group_info = self.group_info_store.get(groupId).await?;
        let group = client
            .load_group(groupId, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let id = group
            .update_users(users)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        self.group_messages_store
            .update_cursor(id, groupId, group.epoch().await as u32)
            .await?;

        self.reconcile_private_channels_of(groupId).await;
        Ok(id)
    }

    pub async fn update_group_channel(
        &self,
        groupId: u64,
        id: u32,
        delete: bool,
        name: String,
        channel_ty: u8,
        default_permissions: u32,
    ) -> anyhow::Result<u64> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is unitialized")?;

        let group_info = self.group_info_store.get(groupId).await?;
        let group = client
            .load_group(groupId, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let old_epoch = group.epoch().await;

        log::info!(
            "updating channel groupId: {}, old_group_epoch: {}",
            group.group_id(),
            old_epoch,
        );

        let commit_id = match group
            .update_channel(id, delete, name, channel_ty, default_permissions)
            .await
        {
            Ok(commit_id) => commit_id,
            Err(err) => {
                log::error!(
                    "failed to update channel {:?}, epoch: {}",
                    err,
                    group.epoch().await
                );
                return Err(anyhow::anyhow!(err));
            }
        };

        log::info!("channel updated, commit_id: {}", commit_id);

        self.group_messages_store
            .update_cursor(commit_id, groupId, group.epoch().await as u32)
            .await?;
        self.reconcile_private_channels_of(groupId).await;
        Ok(commit_id)
    }

    pub async fn update_group_roles(
        &self,
        groupId: u64,
        roles: Vec<crate::group::UpdateRoleProposalFfi>,
    ) -> anyhow::Result<u64> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is unitialized")?;

        let group_info = self.group_info_store.get(groupId).await?;
        let group = client
            .load_group(groupId, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let id = group
            .update_roles(roles)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        self.group_messages_store
            .update_cursor(id, groupId, group.epoch().await as u32)
            .await?;
        self.reconcile_private_channels_of(groupId).await;
        Ok(id)
    }

    pub async fn update_group_roles_in_channel(
        &self,
        groupId: u64,
        channel_id: u32,
        roles: Vec<crate::group::UpdateRoleProposalFfi>,
    ) -> anyhow::Result<u64> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is unitialized")?;

        let group_info = self.group_info_store.get(groupId).await?;
        let group = client
            .load_group(groupId, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let id = group
            .update_roles_in_channel(channel_id, roles)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        self.group_messages_store
            .update_cursor(id, groupId, group.epoch().await as u32)
            .await?;
        self.reconcile_private_channels_of(groupId).await;
        Ok(id)
    }

    pub async fn add_group_member(
        &self,
        group_id: u64,
        username: String,
        role_id: u32,
    ) -> anyhow::Result<()> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is unitialized")?;

        let group_info = self.group_info_store.get(group_id).await?;
        let group = client
            .load_group(group_id, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        self.ensure_private_channel_owner(&group).await?;

        let id = group.add_member(username.clone(), role_id).await?;
        group_snapshots::record_added_by_me(&self.key_value_store, group_id, &username).await;

        self.group_messages_store
            .update_cursor(id, group_id, group.epoch().await as u32)
            .await?;
        sync_group_members(&group, &self.key_value_store, &self.callbacks).await;

        if let Err(err) = self.re_encrypt_and_send_pinned_messages(group_id).await {
            log::warn!("Failed to re-encrypt pinned messages after add_group_member: {:?}", err);
        }

        self.reconcile_private_channels_of(group_id).await;
        Ok(())
    }

    pub async fn request_re_add(&self, group_ids: Vec<u64>) -> anyhow::Result<()> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;

        let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        let url = format!(
            "{}/group/reAdd?address_id={}",
            self.firefly_base_url, address_id
        );

        let response = HTTP_CLIENT
            .post(url)
            .bearer_auth(&token)
            .body(serde_json::to_vec(&group_ids)?)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status code: [{}]: {}",
                response.status(),
                response.text().await?
            ));
        }

        Ok(())
    }

    /// Renews this device's group credential when it is due (group::credential_due) and puts the
    /// current one into every group whose copy of this device's leaf carries an older one, with a
    /// commit replacing the leaf (same member, same address). Groups that fail are tried again on
    /// the next check. Members check each other's credentials whenever someone joins, so one that
    /// expired would keep anyone from joining its groups.
    pub async fn renew_group_credential(&self, token: &str, address_id: u64, device_id: u8) -> anyhow::Result<()> {
        let client = self.ensure_mls_client_initialized().await?;
        let valid_until = client.identity().is_valid_until_secs()?;
        let obtained_at = self
            .key_value_store
            .get(crate::group::GROUP_IDENTITY_OBTAINED_AT_KEY)
            .await
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        let now = crate::utils::get_current_timestamp_seconds_since_epoch();
        // A device that expired on the server and came back registers under a new address, but
        // its credential still names the old one: the server then refuses its group messages
        // ("not a member") and members can't use its key packages. Renew it for the new one.
        let registered_as = client.identity().registered_as().ok();
        let moved = registered_as.is_some_and(|registered| registered != (address_id, device_id));
        if moved {
            log::info!("the group credential names {registered_as:?}, this device is now ({address_id}, {device_id}): renewing it");
        }
        if moved || crate::group::credential_due(valid_until, obtained_at, now) {
            let renewed = client.renew_credential(token.to_string(), device_id, address_id).await?;
            self.key_value_store
                .set(crate::group::GROUP_IDENTITY_KEY, &base64::prelude::BASE64_URL_SAFE_NO_PAD.encode(renewed.to_vec()?))
                .await?;
            self.key_value_store
                .set(crate::group::GROUP_IDENTITY_OBTAINED_AT_KEY, &now.to_string())
                .await?;
            log::info!(
                "renewed the group credential (was valid until {valid_until}, now until {})",
                renewed.is_valid_until_secs()?
            );
            // Packages carrying the old credential are replaced on the next check.
            let _ = self.check_key_packages(token, address_id, device_id).await;
        }

        let identity = client.identity();
        let current = identity.is_valid_until_secs()?;
        for info in self.group_info_store.get_all().await? {
            let Ok(group) = client.load_group(info.id, info.identifier.clone()).await else {
                continue;
            };
            let Ok(in_group) = group.own_credential_valid_until().await else {
                continue;
            };
            if in_group >= current {
                continue;
            }
            match group.update_leaf(&identity).await {
                Ok(id) => {
                    log::info!("renewed this device's credential in group {}", info.id);
                    self.group_messages_store.update_cursor(id, info.id, group.epoch().await as u32).await?;
                }
                // Usually a concurrent commit by another member; tried again next time.
                Err(err) => log::warn!("could not renew this device's credential in group {}: {err:#}", info.id),
            }
        }
        Ok(())
    }

    /// Removes devices that no longer exist (removed, evicted or expired on the server) from the
    /// groups this device is in, where the rules let it: its own user's devices, expired
    /// credentials, and devices older than their user's newest one. Each group is checked at most
    /// once a day unless `force` (after this user removed one of its devices). Returns how many
    /// groups were changed.
    pub async fn remove_gone_devices_from_groups(&self, force: bool) -> anyhow::Result<usize> {
        const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
        let client = self.firefly_mls_client.get().context("firefly_mls_client is unitialized")?;
        let my_username = self.callbacks.name().to_string();
        let token = self.callbacks.get_access_token().await.context("token not found")?;
        let now = crate::utils::get_current_timestamp_seconds_since_epoch();
        let mut changed = 0;
        for info in self.group_info_store.get_all().await? {
            let checked_key = format!("gone-devices-checked:{}", info.id);
            if !force {
                let last = self.key_value_store.get(&checked_key).await.unwrap_or_default().parse::<u64>().unwrap_or(0);
                if now.saturating_sub(last) < CHECK_INTERVAL_SECS {
                    continue;
                }
            }
            let Ok(group) = client.load_group(info.id, info.identifier.clone()).await else {
                continue;
            };
            let devices = group.member_device_addresses().await;
            let mut gone = Vec::new();
            // The server answers with the comma-separated address ids that are gone.
            for chunk in devices.chunks(256) {
                let devices = chunk
                    .iter()
                    .map(|(address_id, device_id, username)| format!("{address_id}.{device_id}.{username}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let response = HTTP_CLIENT
                    .get(format!("{}/user/addresses/gone", self.firefly_base_url))
                    .query(&[("devices", devices)])
                    .bearer_auth(&token)
                    .send()
                    .await?;
                if !response.status().is_success() {
                    // An older server without the endpoint: nothing to learn.
                    return Ok(changed);
                }
                gone.extend(
                    response.text().await?.split(',').filter_map(|id| id.trim().parse::<u64>().ok()),
                );
            }
            // Members whose credential expired are removed even when the server still knows them.
            {
                match group.remove_gone_devices(&my_username, &gone).await {
                    Ok(Some(id)) => {
                        log::info!("removed gone devices {gone:?} from group {}", info.id);
                        self.group_messages_store.update_cursor(id, info.id, group.epoch().await as u32).await?;
                        changed += 1;
                    }
                    Ok(None) => {}
                    // Usually a concurrent commit by another member; checked again next time.
                    Err(err) => {
                        log::warn!("could not remove gone devices from group {}: {err}", info.id);
                        continue;
                    }
                }
            }
            self.key_value_store.set(&checked_key, &now.to_string()).await?;
        }
        Ok(changed)
    }

    pub async fn kick_group_member(&self, groupId: u64, username: String) -> anyhow::Result<()> {
        let client = self
            .firefly_mls_client
            .get()
            .context("firefly_mls_client is unitialized")?;

        let group_info = self.group_info_store.get(groupId).await?;
        let group = client
            .load_group(groupId, group_info.identifier)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        self.ensure_private_channel_owner(&group).await?;

        let id = group.kick_member(username).await?;

        self.group_messages_store
            .update_cursor(id, groupId, group.epoch().await as u32)
            .await?;
        sync_group_members(&group, &self.key_value_store, &self.callbacks).await;

        self.reconcile_private_channels_of(groupId).await;
        Ok(())
    }

    pub async fn delete_group(&self, groupId: u64) -> anyhow::Result<()> {
        if let Some(mls_client) = self.firefly_mls_client.get() {
            if let Ok(group_info) = self.group_info_store.get(groupId).await {
                if let Ok(mls_group) = mls_client.load_group(groupId, group_info.identifier).await {
                    if !mls_group.is_owner().await.unwrap_or(false) {
                        anyhow::bail!("Only the group owner can delete the group");
                    }
                }
            }
        }

        let url = format!("{}/group?id={}", self.firefly_base_url, groupId);
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;
        let resp = HTTP_CLIENT.delete(url).bearer_auth(token).send().await?;

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        log::info!(
            "delete group, response: [{}]: {}",
            status,
            body
        );

        if !status.is_success() {
            anyhow::bail!("Failed to delete group [{}]: {}", status, body);
        }

        forget_group_locally(&self.group_info_store, &self.group_messages_store, groupId).await
    }

    /// Leaves a group: the server stops delivering it to this user's devices and asks the members
    /// who may remove them to commit the removal (a device can't commit its own removal in MLS).
    /// The group is dropped from this device at once; the user's other devices drop it when told.
    pub async fn leave_group(&self, groupId: u64) -> anyhow::Result<()> {
        let url = format!("{}/group/leave?groupId={}", self.firefly_base_url, groupId);
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;
        let resp = HTTP_CLIENT.post(url).bearer_auth(token).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("{}", if body.is_empty() { format!("Failed to leave group [{}]", status) } else { body });
        }
        forget_group_locally(&self.group_info_store, &self.group_messages_store, groupId).await?;
        self.callbacks.on_group_updated(groupId).await;
        Ok(())
    }

    /// Reports a message this device received to the server's moderators (see `message_reports`).
    /// Received direct messages are kept by the app (`on_message`), so `direct_messages` is the
    /// store the app keeps them in; group messages come from this client's own store.
    pub async fn report_message(
        &self,
        request: &crate::message_reports::MessageReportRequest,
        direct_messages: &MessagesStore,
    ) -> anyhow::Result<crate::message_reports::MessageReportOutcome> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;
        crate::message_reports::report_message(
            &self.firefly_base_url,
            &token,
            self.callbacks.name(),
            direct_messages,
            &self.group_messages_store,
            request,
        )
        .await
    }

    /// Carries out the leave requests the server holds for this user's groups (members who left
    /// while no one who may remove them was online).
    async fn process_pending_group_leaves(&self, token: &str) -> anyhow::Result<()> {
        let Some(mls) = self.firefly_mls_client.get() else {
            return Ok(());
        };
        let url = format!("{}/group/leaves", self.firefly_base_url);
        let resp = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;
        if !resp.status().is_success() {
            // Servers before leave requests don't have the route.
            return Ok(());
        }
        let bytes = resp.bytes().await?;
        let requests = deserialize_proto::<firefly::GroupLeaveRequests<'_>>(&bytes)?;
        let requests = requests
            .requests
            .into_iter()
            .map(|r| (r.group_id, r.username.into_owned()))
            .collect();
        handle_group_leave_requests(
            requests,
            mls,
            &self.group_info_store,
            &self.group_messages_store,
            &self.callbacks,
            &self.firefly_base_url,
        )
        .await;
        Ok(())
    }

    pub async fn create_join_link(
        &self,
        group_id: u64,
        expires_in_seconds: u64,
        max_uses: u32,
    ) -> anyhow::Result<String> {
        let req = firefly::Request {
            id: 0,
            payload: firefly::mod_Request::OneOfpayload::createJoinLink(
                firefly::CreateJoinLinkRequest {
                    group_id,
                    expires_in_seconds,
                    max_uses,
                },
            ),
        };

        let bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response<'_>>(&bytes)?;

        if let Some(error) = response.error {
            return Err(anyhow::anyhow!(
                "Server error: {} ({})",
                error.error,
                error.errorCode
            ));
        }

        match response.body {
            firefly::mod_Response::OneOfbody::createJoinLink(res) => Ok(res.token.to_string()),
            _ => Err(anyhow::anyhow!("Unexpected response from server")),
        }
    }

    pub async fn join_via_link(&self, token: &str) -> anyhow::Result<()> {
        let req = firefly::Request {
            id: 0,
            payload: firefly::mod_Request::OneOfpayload::joinViaLink(firefly::JoinViaLinkRequest {
                token: token.into(),
            }),
        };

        let bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response<'_>>(&bytes)?;

        if let Some(error) = response.error {
            return Err(anyhow::anyhow!(
                "Server error: {} ({})",
                error.error,
                error.errorCode
            ));
        }

        match response.body {
            firefly::mod_Response::OneOfbody::joinViaLinkSuccess(_) => Ok(()),
            _ => Err(anyhow::anyhow!("Unexpected response from server")),
        }
    }

    pub async fn sync_group_joins_and_readds(&self) -> anyhow::Result<()> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;
        let address_id = self.addressId.load(std::sync::atomic::Ordering::Relaxed);
        let device_id = self
            .key_stores
            .store()
            .identity_store
            .get_full_identity_key_pair()
            .await
            .map(|i| i.device_id)
            .unwrap_or(0) as u8;

        let _ = self.join_groups(&token, address_id, device_id).await;
        let _ = self
            .add_requested_re_add_group_members(&token, address_id, device_id)
            .await;
        if let Err(err) = self.process_pending_group_leaves(&token).await {
            log::warn!("could not process pending group leaves: {err}");
        }

        Ok(())
    }

    pub fn address_id(&self) -> u64 {
        self.addressId.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn key_stores(&self) -> &Arc<crate::db::ffi_stores::FfiKeyStores> {
        &self.key_stores
    }

    pub fn history_keys_store(&self) -> &HistoryKeysStore {
        &self.history_keys_store
    }

    pub async fn request_group_history(
        &self,
        group_id: u64,
        start_msg_id: u64,
        end_msg_id: u64,
    ) -> anyhow::Result<()> {
        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::createHistoryRequest(
                firefly::CreateHistoryRequest {
                    group_id,
                    start_msg_id,
                    end_msg_id,
                },
            ),
            ..Default::default()
        };
        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;
        if let Some(err) = response.error {
            return Err(anyhow::anyhow!("server error {}: {}", err.errorCode, err.error));
        }
        Ok(())
    }

    pub async fn claim_group_history_request(
        &self,
        group_id: u64,
        request_id: u64,
        start_msg_id: u64,
        end_msg_id: u64,
    ) -> anyhow::Result<bool> {
        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::claimHistoryRequest(
                firefly::ClaimHistoryRequest {
                    group_id,
                    request_id,
                    start_msg_id,
                    end_msg_id,
                },
            ),
            ..Default::default()
        };
        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;
        if let Some(err) = response.error {
            return Err(anyhow::anyhow!("server error {}: {}", err.errorCode, err.error));
        }
        match response.body {
            firefly::mod_Response::OneOfbody::claimHistoryResponse(res) => Ok(res.granted),
            _ => Err(anyhow::anyhow!("unexpected response body for claimHistoryRequest")),
        }
    }

    pub async fn publish_group_history_chunk(
        &self,
        group_id: u64,
        start_msg_id: u64,
        end_msg_id: u64,
        msg_count: u32,
        unencrypted_hash: Vec<u8>,
        chunk_url: String,
    ) -> anyhow::Result<()> {
        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::publishHistoryChunk(
                firefly::PublishHistoryChunkRequest {
                    reserve_only: false,
                    group_id,
                    start_msg_id,
                    end_msg_id,
                    msg_count,
                    unencrypted_hash: unencrypted_hash.into(),
                    chunk_url: chunk_url.into(),
                },
            ),
            ..Default::default()
        };
        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;
        if let Some(err) = response.error {
            return Err(anyhow::anyhow!("server error {}: {}", err.errorCode, err.error));
        }
        Ok(())
    }

    pub async fn disapprove_group_history_chunk(
        &self,
        group_id: u64,
        chunk_id: u64,
        reason: String,
    ) -> anyhow::Result<()> {
        let _ = self.history_keys_store.record_disapproval(group_id, chunk_id, &reason).await;

        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::disapproveHistoryChunk(
                firefly::DisapproveHistoryChunkRequest {
                    group_id,
                    chunk_id,
                    reason: reason.into(),
                },
            ),
            ..Default::default()
        };
        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;
        if let Some(err) = response.error {
            return Err(anyhow::anyhow!("server error {}: {}", err.errorCode, err.error));
        }
        Ok(())
    }

    pub async fn get_group_history_chunks(
        &self,
        group_id: u64,
        since_msg_id: u64,
        until_msg_id: u64,
    ) -> anyhow::Result<Vec<firefly::GroupHistoryChunkItem<'static>>> {
        self.list_group_history_chunks(group_id, since_msg_id, until_msg_id, false).await
    }

    pub async fn list_group_history_chunks(&self, group_id: u64, since_msg_id: u64, until_msg_id: u64, include_unverified: bool) -> anyhow::Result<Vec<firefly::GroupHistoryChunkItem<'static>>> {
        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::getHistoryChunks(
                firefly::GetHistoryChunksRequest {
                    group_id,
                    since_msg_id,
                    until_msg_id,
                    include_unverified,
                },
            ),
            ..Default::default()
        };
        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;
        if let Some(err) = response.error {
            return Err(anyhow::anyhow!("server error {}: {}", err.errorCode, err.error));
        }
        match response.body {
            firefly::mod_Response::OneOfbody::getHistoryChunksResponse(res) => {
                let chunks = res.chunks.into_iter().map(|c| firefly::GroupHistoryChunkItem {
                    id: c.id,
                    group_id: c.group_id,
                    start_msg_id: c.start_msg_id,
                    end_msg_id: c.end_msg_id,
                    msg_count: c.msg_count,
                    unencrypted_hash: c.unencrypted_hash.to_vec().into(),
                    chunk_url: c.chunk_url.to_string().into(),
                    created_at: c.created_at,
                    uploaded_by: c.uploaded_by.to_string().into(),
                    status: c.status,
                    verified: c.verified,
                    disapproved_by: c.disapproved_by.to_string().into(),
                    disapproved_reason: c.disapproved_reason.to_string().into(),
                }).collect();
                Ok(chunks)
            }
            _ => Err(anyhow::anyhow!("unexpected response body for getHistoryChunks")),
        }
    }

    pub async fn get_pending_group_history_requests(
        &self,
        group_ids: Vec<u64>,
    ) -> anyhow::Result<Vec<firefly::GroupHistoryRequestItem<'static>>> {
        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::getPendingHistoryRequests(
                firefly::GetPendingHistoryRequests {
                    group_ids,
                },
            ),
            ..Default::default()
        };
        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;
        if let Some(err) = response.error {
            return Err(anyhow::anyhow!("server error {}: {}", err.errorCode, err.error));
        }
        match response.body {
            firefly::mod_Response::OneOfbody::getPendingHistoryRequestsResponse(res) => {
                let requests = res.requests.into_iter().map(|r| firefly::GroupHistoryRequestItem {
                    id: r.id,
                    group_id: r.group_id,
                    requester_address: r.requester_address,
                    requester_username: r.requester_username.to_string().into(),
                    start_msg_id: r.start_msg_id,
                    end_msg_id: r.end_msg_id,
                    status: r.status,
                    claimed_by: r.claimed_by,
                    created_at: r.created_at,
                }).collect();
                Ok(requests)
            }
            _ => Err(anyhow::anyhow!("unexpected response body for getPendingHistoryRequests")),
        }
    }

    pub async fn close_group_history_request(
        &self,
        group_id: u64,
        request_id: u64,
    ) -> anyhow::Result<()> {
        let req = firefly::Request {
            payload: firefly::mod_Request::OneOfpayload::closeHistoryRequest(
                firefly::CloseHistoryRequest {
                    group_id,
                    request_id,
                },
            ),
            ..Default::default()
        };
        let response_bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&response_bytes)?;
        if let Some(err) = response.error {
            return Err(anyhow::anyhow!("server error {}: {}", err.errorCode, err.error));
        }
        Ok(())
    }

    pub async fn handle_group_history_signal(&self, signal: crate::callbacks::GroupHistorySignal) -> anyhow::Result<()> {
        let name = self.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, async {
            match signal.signal_type {
                0 => {
                    let mut shared = false;
                    for request in self.get_pending_group_history_requests(vec![signal.group_id]).await?.into_iter() {
                        shared |= self.fulfill_group_history(signal.group_id, request.id, request.start_msg_id, request.end_msg_id).await?;
                    }
                    // A device that just joined only takes recent history from the member who
                    // added it: when another member claimed the request, the adder still sends it.
                    if !shared
                        && !signal.username.is_empty()
                        && group_snapshots::added_by_me_recently(&self.key_value_store, signal.group_id, &signal.username).await
                        && self.history_enabled(signal.group_id).await?
                    {
                        self.share_join_snapshots(signal.group_id).await?;
                    }
                }
                1 | 5 => { self.verify_published_chunks(signal.group_id).await?; }
                2 => {
                    if signal.chunk_id != 0 {
                        // Disapprovals are relayed by the server without MLS authentication, so
                        // they may only stop future imports (which the server could withhold
                        // anyway). Already imported chunks were verified against MLS-distributed
                        // keys and hashes, so a relayed signal must not purge them.
                        let _ = self.history_keys_store.record_disapproval(signal.group_id, signal.chunk_id, "Disapproved by peer").await;
                    }
                    self.key_value_store.set(&format!("history_export_cursor:{}", signal.group_id), "0").await?;
                    self.archive_ready_history(signal.group_id).await?;
                }
                6 => { self.archive_ready_history(signal.group_id).await?; }
                8 => { self.resume_snapshots(signal.group_id).await?; }
                7 => {
                    self.re_encrypt_and_send_pinned_messages(signal.group_id).await?;
                }
                _ => {}
            }
            Ok(())
        }).await
    }

    /// Whether the group syncs history. One history operation asks several times, so answers
    /// are cached per account and group: "on" for a few minutes (the server enforces the setting
    /// anyway), "off" briefly so turning history on takes effect soon.
    pub async fn history_enabled(&self, group_id: u64) -> anyhow::Result<bool> {
        const TTL_MS: u64 = 5 * 60 * 1000;
        const OFF_TTL_MS: u64 = 30 * 1000;
        static CACHE: std::sync::LazyLock<std::sync::Mutex<HashMap<(String, u64), (u64, bool)>>> =
            std::sync::LazyLock::new(Default::default);
        let key = (self.callbacks.name().to_string(), group_id);
        let now = crate::utils::get_current_timestamp_millis_since_epoch();
        if let Some((at, enabled)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            if now.saturating_sub(*at) < if *enabled { TTL_MS } else { OFF_TTL_MS } {
                return Ok(*enabled);
            }
        }
        #[derive(serde::Deserialize)]
        struct Policy { group_id: u64, is_member: bool, settings: u32 }
        let token=self.callbacks.get_access_token().await.context("Authentication required")?;
        let response=crate::utils::no_redirect_client(Some(Duration::from_secs(10)))?
            .get(format!("{}/group/policy?id={}",self.firefly_base_url.trim_end_matches('/'),group_id)).bearer_auth(token).send().await?.error_for_status()?;
        let policy: Policy=serde_json::from_slice(&response.bytes().await?)?;
        let enabled = policy.group_id==group_id && policy.is_member && policy.settings & 2 != 0;
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() > 4096 {
            cache.retain(|_, (at, _)| now.saturating_sub(*at) < TTL_MS);
        }
        cache.insert(key, (now, enabled));
        Ok(enabled)
    }

    pub async fn share_group_history_keys(
        &self,
        group_id: u64,
        keys: Vec<firefly::GroupHistoryChunkKey<'static>>,
    ) -> anyhow::Result<u64> {
        anyhow::ensure!(self.history_enabled(group_id).await?, "Group history disabled");
        self.share_history_payload(group_id, firefly::GroupHistoryKeysPayload {keys,chunks:vec![]}).await
    }

    async fn share_history_payload(&self, group_id:u64, payload:firefly::GroupHistoryKeysPayload<'static>)->anyhow::Result<u64> {
        anyhow::ensure!(self.history_enabled(group_id).await?, "Group history disabled");
        let serialized = serialize_proto(&payload)?;
        let text = hex::encode(&serialized);
        let message_type = firefly_protos::MESSAGE_TYPE_HIDDEN | firefly_protos::MESSAGE_TYPE_HISTORY_KEYS;

        let inner = firefly::GroupMessageInner {
            channelId: 0,
            message: firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(
                firefly::MessagePayload {
                    text: text.into(),
                    files: None,
                    ext: firefly::mod_MessagePayload::OneOfext::None,
                    message_type,
                },
            ),
            message_type,
        };

        self.upload_group_message(group_id, inner, 0).await
    }

    /// Send only metadata and per-chunk keys through the authenticated hidden stream.
    /// Recipients still consult the authoritative server before lazy imports.
    pub async fn share_history_manifest(&self, group_id:u64)->anyhow::Result<()> {
        if !self.history_enabled(group_id).await? { return Ok(()); }
        let mut before=0;
        loop {
            let chunks=self.get_group_history_chunks(group_id,0,before).await?;
            if chunks.is_empty() {break;}
            let next=chunks.last().map(|c|c.start_msg_id).unwrap_or(0);
            anyhow::ensure!(next>0 && (before==0 || next<before),"History manifest cursor did not advance");
            let mut keys=Vec::new();
            for chunk in &chunks {
                if let Some((key,nonce))=self.history_keys_store.verified_material(group_id,chunk.start_msg_id,chunk.end_msg_id,&chunk.unencrypted_hash).await? {
                    keys.push(firefly::GroupHistoryChunkKey {group_id,start_msg_id:chunk.start_msg_id,end_msg_id:chunk.end_msg_id,key:key.into(),nonce:nonce.into(),unencrypted_hash:chunk.unencrypted_hash.clone()});
                }
            }
            let complete=chunks.len()<32;
            self.share_history_payload(group_id,firefly::GroupHistoryKeysPayload{keys,chunks}).await?;
            if complete {break;} before=next;
        }
        Ok(())
    }

    /// Automatic archival is bounded and only publishes full 5000-visible-record batches.
    pub async fn archive_ready_history(&self, group_id:u64)->anyhow::Result<()> {
        // Wait instead of dropping another group's archival wake-up.
        let _work=self.history_work.lock().await;
        let progress_key=format!("history_export_cursor:{group_id}");
        let mut cursor=self.key_value_store.get(&progress_key).await.ok().and_then(|s|s.parse::<u64>().ok()).unwrap_or(0);
        for _ in 0..8 {
            let mut scan=cursor.saturating_add(1);
            let mut messages=Vec::new();
            // Skip unreadable channels without treating them as visible records.
            loop {
                let raw=self.group_messages_store.authenticated_history_range(group_id,scan,i64::MAX as u64,DEFAULT_CHUNK_SIZE as u32).await?;
                if raw.is_empty() {break;}
                let end=raw.last().map(|m|m.id).unwrap_or(scan);
                let exhausted=raw.len()<DEFAULT_CHUNK_SIZE;
                messages.extend(self.group_message_store().visible_messages(raw).await?);
                if messages.len()>=DEFAULT_CHUNK_SIZE {messages.truncate(DEFAULT_CHUNK_SIZE);break;}
                if exhausted {break;}
                scan=end.saturating_add(1);
                crate::rt::yield_now().await;
            }
            if messages.len()<DEFAULT_CHUNK_SIZE {return Ok(());}
            if !self.history_enabled(group_id).await? {return Ok(());}
            let mls_group = match self.get_mls_group(group_id).await {
                Ok(g) => g,
                Err(err) => {
                    log::warn!("Could not load MLS group for history archive: {:?}", err);
                    return Ok(());
                }
            };
            if !mls_group.has_full_channel_access().await.unwrap_or(false) {
                log::info!("Skipping history archive for group {}: member lacks full channel access", group_id);
                return Ok(());
            }
            let is_owner = mls_group.is_owner().await.unwrap_or(false);
            let start=messages[0].id;
            let end=messages[messages.len()-1].id;
            // Reuse a peer's active record instead of continually uploading it.
            let existing=self.list_group_history_chunks(group_id,start,end.saturating_add(1),true).await?;
            if let Some(chunk)=existing.iter().filter(|c|c.status==0 && c.start_msg_id<=start && c.end_msg_id>=start).max_by_key(|c|c.end_msg_id) {
                if !chunk.verified {
                    if let Some((key,nonce))=self.history_keys_store.verified_material(group_id,chunk.start_msg_id,chunk.end_msg_id,&chunk.unencrypted_hash).await? {
                        self.share_group_history_keys(group_id,vec![firefly::GroupHistoryChunkKey{group_id,start_msg_id:chunk.start_msg_id,end_msg_id:chunk.end_msg_id,key:key.into(),nonce:nonce.into(),unencrypted_hash:chunk.unencrypted_hash.clone()}]).await?;
                    }
                }
                cursor=chunk.end_msg_id;
            } else {
                if !is_owner {
                    crate::rt::sleep(std::time::Duration::from_millis(500)).await;
                }
                if !self.claim_group_history_request(group_id,0,start,end).await? {
                    let cb = self.callbacks.clone();
                    let u = self.callbacks.name().to_string();
                    crate::rt::spawn(async move {
                        crate::rt::sleep(std::time::Duration::from_secs(5)).await;
                        cb.on_group_history_signal(crate::callbacks::GroupHistorySignal {
                            group_id, signal_type: 6, request_id: 0, chunk_id: 0, username: u,
                        }).await;
                    });
                    return Ok(());
                }
                let packed=pack_messages_into_chunk(&messages)?;
                validate_chunk_records(&messages,group_id,start,end,packed.msg_count)?;
                let url=self.upload_chunk_blob(group_id,packed.blob,start,end,&packed.unencrypted_hash).await?;
                self.history_keys_store.save_verified_key(group_id,start,end,&packed.unencrypted_hash,&packed.key,&packed.nonce).await?;
                // This device's own key is the chunk's key, whatever key a member sent for it first.
                self.history_keys_store.promote_key(group_id,start,end,&packed.unencrypted_hash,&packed.key,&packed.nonce).await?;
                self.publish_group_history_chunk(group_id,start,end,packed.msg_count,packed.unencrypted_hash.clone(),url).await?;
                self.share_group_history_keys(group_id,vec![firefly::GroupHistoryChunkKey{group_id,start_msg_id:start,end_msg_id:end,key:packed.key.into(),nonce:packed.nonce.into(),unencrypted_hash:packed.unencrypted_hash.into()}]).await?;
                cursor=end;
            }
            self.key_value_store.set(&progress_key,&cursor.to_string()).await?;
        }
        // Yield after eight batches, then resume through the coalescing worker.
        self.callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal {
            group_id, signal_type: 6, request_id: 0, chunk_id: 0,
            username: self.callbacks.name().to_string(),
        }).await;
        Ok(())
    }

    pub fn set_cdn_url(&self, url: String) {
        if let Ok(mut cdn) = self.cdn_base_url.write() {
            *cdn = Some(url);
        }
    }

    pub fn get_cdn_url(&self) -> String {
        if let Ok(cdn) = self.cdn_base_url.read() {
            if let Some(ref url) = *cdn {
                return url.trim_end_matches('/').to_string();
            }
        }
        if let Ok(env_url) = std::env::var("FIREFLY_CDN_URL").or_else(|_| std::env::var("CDN_URL")) {
            return env_url.trim_end_matches('/').to_string();
        }
        format!("{}/cdn", self.firefly_base_url.trim_end_matches('/'))
    }

    pub async fn upload_chunk_blob(
        &self,
        group_id: u64,
        blob_bytes: Vec<u8>,
        start: u64,
        end: u64,
        hash: &[u8],
    ) -> anyhow::Result<String> {
        let token = self
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;
        let cdn_base = self.get_cdn_url();
        let cdn_base = cdn_base.trim_end_matches('/');
        // Generate random ID for CDN chunk
        let random_id = format!("{:016x}{:016x}", rand::random::<u64>(), rand::random::<u64>());
        let upload_url = format!("{}/group_chunks/{}/{}", cdn_base, group_id, random_id);

        anyhow::ensure!(blob_bytes.len() <= MAX_CHUNK_BYTES, "History upload exceeds limit");
        let upload_url = history_chunk_url(cdn_base, &upload_url, group_id)?;
        // Reserve cleanup evidence before any object can reach storage. A crash
        // between PUT and metadata publication must not create an untracked blob.
        let reservation=firefly::Request {payload:firefly::mod_Request::OneOfpayload::publishHistoryChunk(firefly::PublishHistoryChunkRequest{group_id,start_msg_id:start,end_msg_id:end,msg_count:DEFAULT_CHUNK_SIZE as u32,unencrypted_hash:hash.to_vec().into(),chunk_url:upload_url.to_string().into(),reserve_only:true}),..Default::default()};
        let bytes=self.request(reservation).await?;
        let reply=deserialize_proto::<firefly::Response>(&bytes)?;
        if let Some(error)=reply.error {anyhow::bail!("History upload reservation denied: {}",error.error);}
        let response = crate::utils::no_redirect_client(Some(Duration::from_secs(30)))?
            .put(upload_url.clone())
            .bearer_auth(token)
            .header("Content-Type", "application/octet-stream")
            .body(blob_bytes)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "upload chunk blob to cdn failed [{}]: {}",
                response.status(),
                response.text().await?
            ));
        }

        Ok(upload_url.to_string())
    }

    pub async fn download_chunk_blob(&self, group_id: u64, url_or_path: &str) -> anyhow::Result<Vec<u8>> {
        crate::history::download_history_blob(&self.get_cdn_url(), group_id, url_or_path).await
    }

    pub async fn approve_group_history_chunk(&self, group_id: u64, chunk_id: u64, hash: Vec<u8>) -> anyhow::Result<()> {
        let req = firefly::Request { payload: firefly::mod_Request::OneOfpayload::approveHistoryChunk(firefly::ApproveHistoryChunkRequest { group_id, chunk_id, unencrypted_hash: hash.into() }), ..Default::default() };
        let bytes = self.request(req).await?;
        let response = deserialize_proto::<firefly::Response>(&bytes)?;
        if let Some(error) = response.error { anyhow::bail!("History approval rejected: {}", error.error); }
        Ok(())
    }

    pub async fn set_direct_message_pin(&self, other: String, message_id: u64, pinned: bool) -> anyhow::Result<()> {
        let token=self.callbacks.get_access_token().await.context("token not found")?;
        let before=self.messages_store.get_last_messages_of(&other,i64::MAX,100_000).await?;
        let old=before.iter().find(|m|m.id==message_id).ok_or_else(||anyhow::anyhow!("Message unavailable for pinning"))?.message_type;
        let next=if pinned {old|firefly_protos::MESSAGE_TYPE_PINNED}else{old&!firefly_protos::MESSAGE_TYPE_PINNED};
        self.messages_store.update_message_type(&other,message_id,next).await?;
        let pins=self.messages_store.get_pinned_messages_of(&other).await?;
        match crate::direct_pins::publish(&self.firefly_base_url,&token,&other,&pins).await {
            Ok(secret)=>{if let Err(e)=self.send_direct_pin_snapshot(&other,secret).await {self.messages_store.update_message_type(&other,message_id,old).await?;return Err(e)}Ok(())},
            Err(e)=>{self.messages_store.update_message_type(&other,message_id,old).await?;Err(e)}
        }
    }
    async fn send_direct_pin_snapshot(&self, other: &str, secret: firefly::DirectPinSnapshotSecret<'static>) -> anyhow::Result<()> {
        let payload = serialize_proto(&firefly::UserMessageInner {
            message: firefly::mod_UserMessageInner::OneOfmessage::directPinSnapshot(secret),
            nonce: rng().next_u32(),
            message_type: firefly_protos::MESSAGE_TYPE_HIDDEN,
        })?
        .to_vec();
        // 1. Sync encryption key capability to the chat participant (other user)
        self.encrypt_and_send_internal(other, &payload, firefly_protos::MESSAGE_TYPE_HIDDEN).await?;
        // 2. Sync encryption key capability between own sibling devices
        let my_username = self.callbacks.name();
        if !my_username.is_empty() && my_username != other {
            if let Err(e) = self.encrypt_and_send_internal(my_username, &payload, firefly_protos::MESSAGE_TYPE_HIDDEN).await {
                log::warn!("Failed to sync direct pin snapshot to sibling devices: {e}");
            }
        }
        Ok(())
    }

    /// Asks this user's other devices for direct messages with `other` older than `before_id`.
    /// Returns the request id and how the server routed it (0 = a connected device, 1 = waking a
    /// device, 2 = no other device can answer); the answer arrives as `on_direct_history_page`.
    pub async fn request_direct_history(&self, other: &str, before_id: u64, limit: u32) -> anyhow::Result<(u64, u32)> {
        let bytes = self
            .request(firefly::Request {
                payload: firefly::mod_Request::OneOfpayload::requestDirectHistory(firefly::DirectHistoryRequest {
                    other: other.into(),
                    before_id,
                    limit,
                    ..Default::default()
                }),
                id: 0,
            })
            .await?;
        let response = deserialize_proto::<firefly::Response<'_>>(&bytes)?;
        if let Some(error) = response.error {
            return Err(anyhow::anyhow!("[{}], {}", error.errorCode, error.error));
        }
        match response.body {
            firefly::mod_Response::OneOfbody::directHistoryStatus(status) => Ok((status.request_id, status.status)),
            _ => Err(anyhow::anyhow!("unexpected response to a direct history request")),
        }
    }

    /// Sends older direct messages to the device of this user that asked for them, end-to-end
    /// encrypted to that device only.
    pub async fn send_direct_history_page(
        &self,
        request: &crate::callbacks::DirectHistoryRequest,
        messages: &[crate::db::messages::UserMessage],
        has_more: bool,
    ) -> anyhow::Result<()> {
        let username = self.callbacks.name().to_string();
        let payload = serialize_proto(&firefly::UserMessageInner {
            message: firefly::mod_UserMessageInner::OneOfmessage::directHistory(firefly::DirectHistoryPage {
                request_id: request.request_id,
                other: request.other.as_str().into(),
                messages: messages
                    .iter()
                    .map(|m| firefly::DirectHistoryRecord {
                        id: m.id,
                        sent_by_other: m.sent_by_other,
                        message: m.message.as_slice().into(),
                        message_type: m.message_type,
                    })
                    .collect(),
                has_more,
            }),
            nonce: rng().next_u32(),
            message_type: firefly_protos::MESSAGE_TYPE_HIDDEN,
        })?
        .to_vec();
        let device_id = u8::try_from(request.requester_device_id).map_err(|_| anyhow::anyhow!("invalid device id"))?;
        // The asking device is usually new: set up a session with it from its pre-key bundle,
        // accepting only a device of this account.
        if self.key_stores.store().address_store.get_by_id(request.requester_address).await?.is_none() {
            let token = self.callbacks.get_access_token().await.context("token not found")?;
            let allowed = [username.as_str()];
            self.get_and_process_pre_key_bundles_per_ids(&[request.requester_address], Some(&allowed[..]), &token)
                .await?;
            anyhow::ensure!(
                self.key_stores.store().address_store.get_by_id(request.requester_address).await?.is_some(),
                "the asking device has no keys"
            );
        }
        // Only a device the user approved gets history, checked against the keys used below.
        anyhow::ensure!(
            self.own_device_trust(request.requester_address, request.requester_device_id).await
                == crate::db::own_devices::OwnDeviceTrust::Trusted,
            "device {} of this account is not trusted",
            request.requester_address
        );
        let message = self
            .create_encrypted_message(
                ProtocolAddress::new(username, DeviceId::new(device_id)?),
                request.requester_address,
                firefly_protos::USER_MESSAGE_SETTINGS_PROTOCOL | 1,
                payload,
            )
            .await?;
        let bytes = self
            .request(firefly::Request {
                payload: firefly::mod_Request::OneOfpayload::uploadUserMessage(firefly::UploadUserMessage {
                    messages: vec![message],
                }),
                id: 0,
            })
            .await?;
        let response = deserialize_proto::<firefly::Response<'_>>(&bytes)?;
        if let Some(error) = response.error {
            return Err(anyhow::anyhow!("[{}], {}", error.errorCode, error.error));
        }
        Ok(())
    }

    pub async fn send_backup_key_sync(
        &self,
        sync: firefly_protos::firefly::DirectBackupKeySync<'static>,
    ) -> anyhow::Result<()> {
        let payload = firefly_protos::serialize_proto(&firefly_protos::firefly::UserMessageInner {
            message: firefly_protos::firefly::mod_UserMessageInner::OneOfmessage::backupKeySync(sync),
            nonce: rand::rng().next_u32(),
            message_type: 0,
        })?
        .to_vec();
        // The key decrypts the account's direct-message backup: only devices the user approved.
        let sent = self.send_to_trusted_own_devices(&payload, false).await?;
        log::info!("sent a backup key sync to {sent} trusted devices");
        Ok(())
    }

    pub async fn fulfill_group_history(&self, group_id:u64, request_id:u64, start_msg_id:u64, end_msg_id:u64)->anyhow::Result<bool> {
        if !self.history_enabled(group_id).await? {return Ok(false);}
        if !self.claim_group_history_request(group_id,request_id,start_msg_id,end_msg_id).await? {return Ok(false);}
        // Only complete thousand-message batches are archived. Requests also
        // repair missed join-time key delivery without republishing old blobs.
        self.archive_ready_history(group_id).await?;
        self.share_join_snapshots(group_id).await?;
        self.close_group_history_request(group_id,request_id).await?;
        Ok(true)
    }

    /// Opens a downloaded history chunk with the keys this device holds for it, the first kept
    /// first (see `HistoryKeysStore::save_key_from`); a later one that opens it becomes its key.
    /// On failure, tells whether a key the chunk's uploader sent was among those that failed.
    async fn open_history_chunk(&self, group_id: u64, chunk: &firefly::GroupHistoryChunkItem<'_>, blob: &[u8]) -> Result<Vec<GroupMessage>, bool> {
        let candidates = self
            .history_keys_store
            .chunk_key_candidates(group_id, chunk.start_msg_id, chunk.end_msg_id, &chunk.unencrypted_hash)
            .await
            .map_err(|_| false)?;
        let mut uploader_key_failed = false;
        for (index, (key, nonce, sender)) in candidates.iter().enumerate() {
            let opened = decrypt_and_unpack_chunk(blob, key, &chunk.unencrypted_hash).and_then(|records| {
                validate_chunk_records(&records, group_id, chunk.start_msg_id, chunk.end_msg_id, chunk.msg_count)?;
                Ok(records)
            });
            match opened {
                Ok(records) => {
                    if index > 0 {
                        log::warn!("group {group_id}: history chunk {} opened with a later key; the first one was wrong", chunk.id);
                        if let Err(err) = self.history_keys_store.promote_key(group_id, chunk.start_msg_id, chunk.end_msg_id, &chunk.unencrypted_hash, key, nonce).await {
                            log::warn!("could not keep the working key of history chunk {}: {err:#}", chunk.id);
                        }
                    }
                    return Ok(records);
                }
                Err(_) => {
                    if sender.as_deref() == Some(chunk.uploaded_by.as_ref()) {
                        uploader_key_failed = true;
                    }
                }
            }
        }
        Err(uploader_key_failed)
    }

    pub async fn fetch_and_verify_group_history(&self, group_id: u64, since: u64, until: u64) -> anyhow::Result<usize> {
        Ok(self.import_group_history_page(group_id, since, until).await?.imported_count)
    }

    pub async fn import_group_history_page(&self, group_id: u64, since: u64, until: u64) -> anyhow::Result<HistoryImportPage> {
        if !self.history_enabled(group_id).await? { return Ok(HistoryImportPage::default()); }
        let chunks = self.get_group_history_chunks(group_id, since, until).await?;
        let mut page = HistoryImportPage::default();
        for chunk in chunks.iter().take(8) {
            page.next_before = Some(chunk.start_msg_id);
            if !chunk.verified || chunk.status != 0 || self.history_keys_store.is_chunk_disapproved(group_id, chunk.id).await? { continue; }
            if self.history_keys_store.is_imported(group_id, chunk.id, &chunk.unencrypted_hash).await? { continue; }
            if self.history_keys_store.verified_key(group_id, chunk.start_msg_id, chunk.end_msg_id, &chunk.unencrypted_hash).await?.is_none() { page.pending = true; continue; }
            let blob = self.download_chunk_blob(group_id, &chunk.chunk_url).await?;
            // No key we hold opens it (a member may have sent a wrong one first): wait for more.
            let Ok(records) = self.open_history_chunk(group_id, chunk, &blob).await else { page.pending = true; continue; };
            // Read policy is checked again when returning rows to callers. Imports
            // never overwrite live messages and never become evidence for a vote.
            page.imported_count += self.group_messages_store.import_verified_history(group_id, chunk.id, &chunk.unencrypted_hash, &records).await?;
        }
        page.has_more = chunks.len() > 8;
        Ok(page)
    }

    pub async fn verify_published_chunks(&self, group_id: u64) -> anyhow::Result<()> {
        let mls_group = match self.get_mls_group(group_id).await {
            Ok(g) => g,
            Err(err) => {
                log::warn!("Could not load MLS group for history verification: {:?}", err);
                return Ok(());
            }
        };
        if !mls_group.has_full_channel_access().await.unwrap_or(false) {
            log::info!("Skipping history chunk verification for group {}: member lacks full channel access", group_id);
            return Ok(());
        }
        let cursor_key=format!("history_verify_cursor:{group_id}");
        let mut before=self.key_value_store.get(&cursor_key).await.ok().and_then(|s|s.parse::<u64>().ok()).unwrap_or(0);
        // Every member is told about a new chunk at once and one approval verifies it: wait a
        // random moment so usually a single member downloads it, the rest see it verified.
        crate::rt::sleep(Duration::from_millis(rand::random::<u64>() % 15_000)).await;
        for _ in 0..8 {
        let chunks = self.list_group_history_chunks(group_id, 0, before, true).await?;
        let complete=chunks.len()<32;
        let next=chunks.last().map(|c|c.start_msg_id).unwrap_or(0);
        for chunk in chunks {
            if chunk.verified || chunk.uploaded_by == self.callbacks.name() || self.history_keys_store.is_chunk_disapproved(group_id, chunk.id).await? { continue; }
            if self.history_keys_store.verified_key(group_id, chunk.start_msg_id, chunk.end_msg_id, &chunk.unencrypted_hash).await?.is_none() { continue; }
            // Approval needs every message of the chunk received here; skip the download when
            // there are fewer (a device that joined later, a sparse member).
            if self.group_messages_store.authenticated_history_count(group_id, chunk.start_msg_id, chunk.end_msg_id).await? < chunk.msg_count as u64 { continue; }
            let blob = match self.download_chunk_blob(group_id,&chunk.chunk_url).await {
                Ok(blob)=>blob,
                Err(err)=>{log::debug!("Peer chunk unavailable for verification: {}",err);continue;}
            };
            let records = match self.open_history_chunk(group_id, &chunk, &blob).await {
                Ok(records) => records,
                // Only the uploader's own key failing shows the chunk is bad; a key another
                // member sent may simply be wrong, so this device abstains then.
                Err(uploader_key_failed) => {
                    if uploader_key_failed {
                        self.disapprove_group_history_chunk(group_id, chunk.id, "Invalid history chunk".into()).await?;
                    }
                    continue;
                }
            };
            let ids: Vec<u64> = records.iter().map(|r| r.id).collect();
            let local = self.group_messages_store.authenticated_history_ids(group_id, &ids).await?;
            // Sparse channels are legitimate. Missing independent evidence means
            // abstention, never an approval based only on the publisher's hash.
            if local.len() != records.len() { continue; }
            if compute_unencrypted_hash(&local)? == chunk.unencrypted_hash.as_ref() {
                self.approve_group_history_chunk(group_id, chunk.id, chunk.unencrypted_hash.into_owned()).await?;
            } else {
                self.disapprove_group_history_chunk(group_id, chunk.id, "History differs from authenticated local messages".into()).await?;
            }
        }
        if complete || next==0 || (before!=0 && next>=before) {
            self.key_value_store.set(&cursor_key,"0").await?;
            return Ok(());
        }
        before=next;
        self.key_value_store.set(&cursor_key,&before.to_string()).await?;
        }
        self.callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal {
            group_id, signal_type: 5, request_id: 0, chunk_id: 0,
            username: self.callbacks.name().to_string(),
        }).await;
        Ok(())
    }

}

async fn sync_group_members(
    group: &FfiMlsGroup,
    key_value_store: &KeyValueStore,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
) {
    crate::members::sync_group_members(group, key_value_store, callbacks.as_ref()).await;
}

/// A device that can't apply a commit the server accepted (its credential checks fail on it, or
/// it computes a different group state) asks to be re-added: a member replaces its leaf and it
/// joins again from a Welcome, keeping its local history. At most every few hours per group.
async fn request_re_add_for_stuck_group(
    group: &FfiMlsGroup,
    key_value_store: &KeyValueStore,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    commit_id: u64,
    err: &anyhow::Error,
) {
    const INTERVAL_SECS: u64 = 6 * 60 * 60;
    let group_id = group.group_id();
    log::error!(
        "group {group_id} is stuck at epoch {}: commit {commit_id} can't be applied: {err:#}",
        group.epoch().await
    );
    let key = format!("stuck-group-re-add-requested:{group_id}");
    let now = crate::utils::get_current_timestamp_seconds_since_epoch();
    let last = key_value_store.get(&key).await.unwrap_or_default().parse::<u64>().unwrap_or(0);
    if now.saturating_sub(last) < INTERVAL_SECS {
        return;
    }
    let Some(token) = callbacks.get_access_token().await else {
        return;
    };
    match group.request_own_re_add(&token).await {
        Ok(()) => {
            log::info!("asked to be re-added to group {group_id}");
            if let Err(err) = key_value_store.set(&key, &now.to_string()).await {
                log::warn!("could not record the re-add request for group {group_id}: {err:#}");
            }
        }
        Err(err) => log::warn!("asking to be re-added to group {group_id} failed: {err:#}"),
    }
}

/// Where this device reports how commits went (see firefly-core's `COMMIT_APPLIED`).
#[derive(Clone)]
pub(crate) struct CommitReports {
    base_url: String,
    address_id: u64,
}

impl CommitReports {
    pub(crate) fn new(base_url: &str, address_id: u64) -> Self {
        Self { base_url: base_url.to_string(), address_id }
    }

    /// Sends a `GroupCommitReport` in the background. Servers without commit disputes answer
    /// 404, which changes nothing.
    fn send(
        &self,
        callbacks: &Arc<dyn FireflyWsClientCallback>,
        group_id: u64,
        commit_id: u64,
        epoch: u32,
        reason: u32,
    ) {
        if self.address_id == 0 || commit_id == 0 {
            return;
        }
        let this = self.clone();
        let callbacks = callbacks.clone();
        crate::rt::spawn(async move {
            match this.report(&callbacks, group_id, commit_id, epoch, reason).await {
                Ok(status) if reason != firefly_core::COMMIT_APPLIED => log::info!(
                    "group {group_id}: dispute of commit {commit_id} answered {status}"
                ),
                Ok(_) => {}
                Err(err) => log::warn!("group {group_id}: reporting commit {commit_id} failed: {err:#}"),
            }
        });
    }

    async fn report(
        &self,
        callbacks: &Arc<dyn FireflyWsClientCallback>,
        group_id: u64,
        commit_id: u64,
        epoch: u32,
        reason: u32,
    ) -> anyhow::Result<reqwest::StatusCode> {
        let token = callbacks.get_access_token().await.context("token not found")?;
        let body = serialize_proto(&firefly::GroupCommitReport {
            group_id,
            commit_id,
            epoch,
            address: self.address_id,
            reason,
        })?;
        let response = HTTP_CLIENT
            .post(format!("{}/group/commit/report", self.base_url))
            .bearer_auth(token)
            .body(body)
            .send()
            .await?;
        Ok(response.status())
    }

    /// This device can't follow the group any more: ask its members to add it again (the usual
    /// re-add; a Welcome then replaces the local group state). At most every 5 minutes per group.
    async fn ask_to_be_re_added(
        &self,
        callbacks: &Arc<dyn FireflyWsClientCallback>,
        key_value_store: &KeyValueStore,
        group_id: u64,
    ) {
        const INTERVAL_MS: u64 = 5 * 60_000;
        let key = format!("group_commit_readd_asked_at:{group_id}");
        let now = crate::utils::get_current_timestamp_millis_since_epoch();
        let last = key_value_store
            .get(&key)
            .await
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        if now.saturating_sub(last) < INTERVAL_MS || self.address_id == 0 {
            return;
        }
        let _ = key_value_store.set(&key, &now.to_string()).await;
        let result: anyhow::Result<()> = async {
            let token = callbacks.get_access_token().await.context("token not found")?;
            let response = HTTP_CLIENT
                .post(format!("{}/group/reAdd?address_id={}", self.base_url, self.address_id))
                .bearer_auth(token)
                .body(serde_json::to_vec(&[group_id])?)
                .send()
                .await?;
            if !response.status().is_success() {
                anyhow::bail!("[{}] {}", response.status(), response.text().await.unwrap_or_default());
            }
            Ok(())
        }
        .await;
        match result {
            Ok(()) => log::info!("group {group_id}: asked to be re-added"),
            Err(err) => log::warn!("group {group_id}: asking to be re-added failed: {err:#}"),
        }
    }
}

fn applied_commit_key(group_id: u64) -> String {
    format!("group_commit_applied:{group_id}")
}

fn commit_digest(message: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(message))
}

/// Remembers which commit took the group to `epoch` on this device.
async fn remember_applied_commit(key_value_store: &KeyValueStore, group_id: u64, epoch: u64, message: &[u8]) {
    let value = format!("{epoch}:{}", commit_digest(message));
    if let Err(err) = key_value_store.set(&applied_commit_key(group_id), &value).await {
        log::warn!("group {group_id}: remembering the applied commit failed: {err:#}");
    }
}

/// After joining from a Welcome: no commit of this device's led to its epoch.
async fn forget_applied_commit(key_value_store: &KeyValueStore, group_id: u64) {
    if let Err(err) = key_value_store.set(&applied_commit_key(group_id), "").await {
        log::warn!("group {group_id}: clearing the applied commit failed: {err:#}");
    }
}

/// Whether this device applied a commit other than `message` to reach `epoch`. Unknown (e.g. the
/// device's own commits, a Welcome, or ones applied before this was recorded) counts as no.
async fn applied_other_commit(key_value_store: &KeyValueStore, group_id: u64, epoch: u64, message: &[u8]) -> bool {
    let Ok(value) = key_value_store.get(&applied_commit_key(group_id)).await else {
        return false;
    };
    let Some((stored_epoch, digest)) = value.split_once(':') else {
        return false;
    };
    stored_epoch.parse::<u64>().ok() == Some(epoch) && digest != commit_digest(message)
}

/// The server withdrew a commit (see `GroupCommitWithdrawn`). A device that applied it is past the
/// group's epoch for good and asks to be re-added.
async fn on_group_commit_withdrawn(
    withdrawn: &firefly::GroupCommitWithdrawn,
    firefly_mls_client: &FfiMlsClient,
    group_info_store: &GroupInfoStore,
    key_value_store: &KeyValueStore,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    reports: &CommitReports,
) -> anyhow::Result<()> {
    let group_id = withdrawn.group_id;
    let Ok(info) = group_info_store.get(group_id).await else {
        return Ok(());
    };
    let group = firefly_mls_client
        .load_group(group_id, info.identifier)
        .await
        .map_err(|err| anyhow::anyhow!(err))?;
    let epoch = group.epoch().await;
    log::info!(
        "group {group_id}: commit {} withdrawn, group back at epoch {}, this device at {epoch}",
        withdrawn.commit_id,
        withdrawn.epoch
    );
    if epoch > withdrawn.epoch as u64 {
        reports.ask_to_be_re_added(callbacks, key_value_store, group_id).await;
    }
    callbacks.on_group_updated(group_id).await;
    Ok(())
}

/// Field 15 of GroupMessageInner, wire type fixed64: the random salt senders append to what they
/// encrypt (see `upload_group_message`); reserved in message.proto, skipped by every reader.
const GROUP_MESSAGE_SALT_TAG: u8 = (15 << 3) | 1;

async fn on_group_message(
    msg: &firefly::GroupMessage<'_>,
    firefly_mls_client: &FfiMlsClient,
    group_info_store: &GroupInfoStore,
    group_message_store: &GroupMessagesStore,
    history_keys_store: &HistoryKeysStore,
    key_value_store: &KeyValueStore,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    is_commit: bool,
    reports: &CommitReports,
) -> anyhow::Result<()> {
    let _ = key_value_store
        .update_last_received_message_id(msg.id)
        .await;

    let groupId = msg.groupId;
    let group = match group_info_store.get(groupId).await {
        Ok(g) => g,
        Err(_) => {
            log::warn!(
                "received group message for unknown group {}, skipping until sync",
                groupId
            );
            return Ok(());
        }
    };

    let group = firefly_mls_client
        .load_group(groupId, group.identifier)
        .await
        .map_err(|err| anyhow::anyhow!(err))?;

    let current_epoch = group.epoch().await;
    log::info!(
        "Processing group message: group {} id {}, epoch {}, local epoch {}",
        groupId,
        msg.id,
        msg.epoch,
        current_epoch
    );

    // Commits from an earlier epoch are applied already. An application message from one can
    // still be read (sent just before a commit this device applied first, its own above all);
    // the group refuses it if a leaf changed hands since.
    let parsed = mls_rs::MlsMessage::from_bytes(&msg.message).ok();
    let application = parsed
        .as_ref()
        .is_some_and(|message| firefly_core::is_application_message(message));
    // For a commit, the epoch it was made in (msg.epoch is the epoch it led to, or for copies
    // kept with the messages the epoch it was made in).
    let commit_epoch = parsed.as_ref().and_then(firefly_core::commit_epoch);
    if let Some(made_in) = commit_epoch {
        if made_in + 1 == current_epoch {
            // The commit that led to this device's epoch. If this device applied a different
            // one, it is on a branch the group dropped (that commit was withdrawn).
            if applied_other_commit(key_value_store, groupId, current_epoch, &msg.message).await {
                log::warn!(
                    "group {} epoch {}: this device applied a different commit than the group's {}; asking to be re-added",
                    groupId, current_epoch, msg.id
                );
                reports.ask_to_be_re_added(callbacks, key_value_store, groupId).await;
            }
            return Ok(());
        }
    }
    if msg.epoch < current_epoch as u32 && !application {
        log::info!("Skipping old message (group {} id {})", groupId, msg.id);
        return Ok(());
    }

    if is_commit && msg.epoch == current_epoch as u32 {
        log::info!(
            "Skipping redundant commit message (group {} id {})",
            groupId,
            msg.id
        );
        return Ok(());
    }

    let server_time = firefly_core::utils::server_id_time_secs(msg.id);
    let message = match group.process_at(msg.message.to_vec(), server_time).await {
        Ok(message) => message,
        Err(err) if err.downcast_ref::<firefly_core::rules::MessagePermissionDenied>().is_some() => {
            // Consume rejected messages without storing plaintext or emitting callbacks.
            // Advancing the cursor also prevents an offline-sync retry loop.
            group_message_store.update_cursor(msg.id, groupId, group.epoch().await as u32).await?;
            return Ok(());
        }
        Err(err) => {
            // A commit made in this device's epoch that it can't process for a reason the server
            // can't check (a bad tag or path secret) is the committer's doing: dispute it, so the
            // group can drop it instead of leaving this device behind (if the server finds the
            // commit confirmed, it asks the members to re-add this device instead).
            let dispute_reason = firefly_core::commit_dispute_reason(&err);
            if let (Some(made_in), Some(reason)) = (commit_epoch, dispute_reason) {
                if made_in == current_epoch {
                    log::warn!(
                        "group {} commit {} (epoch {}) can't be processed ({:?}); disputing it",
                        groupId, msg.id, made_in, err
                    );
                    reports.send(callbacks, groupId, msg.id, made_in as u32, reason);
                }
            } else {
                // Any other permanent failure on the next commit (framed in our epoch; the
                // server labels it with either epoch) is this device's own (e.g. its clock):
                // it is stuck at its epoch and asks to be re-added.
                let framed_epoch = mls_rs::MlsMessage::from_bytes(&msg.message).ok().and_then(|m| m.epoch());
                if !application
                    && framed_epoch == Some(current_epoch)
                    && firefly_core::is_permanent_commit_failure(&err)
                {
                    request_re_add_for_stuck_group(&group, key_value_store, callbacks, msg.id, &err).await;
                }
            }
            return Err(err);
        }
    };

    let epoch = group.epoch().await as u32;
    match message {
        crate::group::FireflyMlsReceivedMessage::Message(encrypted_group_message) => {
            // The sender's hash (0 from older clients) must match what it encrypted. A message
            // whose hash doesn't could never be verified if reported, so it is never shown.
            if msg.hashValue != 0
                && firefly_protos::message_hash(&encrypted_group_message.message) != msg.hashValue
            {
                log::warn!(
                    "group {} message {} from {}: hash does not match its content, dropping it",
                    groupId, msg.id, encrypted_group_message.sender
                );
                group_message_store.update_cursor(msg.id, groupId, epoch).await?;
                return Ok(());
            }
            let inner = deserialize_proto::<firefly::GroupMessageInner>(&encrypted_group_message.message).ok();
            // Pin/history features were not released. Legacy per-message pin
            // controls must not bypass the authoritative 50-record snapshot cap.
            if inner.as_ref().is_some_and(|i|matches!(&i.message,firefly::mod_GroupMessageInner::OneOfmessage::pinUpdate(_) | firefly::mod_GroupMessageInner::OneOfmessage::pinSnapshot(_))) {
                group_message_store.update_cursor(msg.id,groupId,epoch).await?;
                return Ok(());
            }

            if let Some(firefly::GroupMessageInner{message:firefly::mod_GroupMessageInner::OneOfmessage::syncBundle(bundle),..})=inner.as_ref() {
                // MLS already consumed this message, so a rejected bundle must not abort
                // before the cursor advances (that would stall group sync forever).
                let sender = encrypted_group_message.sender.as_str();
                let sender_can_pin = bundle.pinned.is_some() && group.can_pin_everywhere(sender).await.unwrap_or(false);
                match group_snapshots::accept_bundle(key_value_store,history_keys_store,groupId,bundle,sender,callbacks.name(),sender_can_pin).await {
                    Ok(_) => callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal{group_id:groupId,signal_type:8,request_id:0,chunk_id:0,username:encrypted_group_message.sender.clone()}).await,
                    Err(err) => log::warn!("rejected sync bundle in group {} message {} from {}: {}", groupId, msg.id, encrypted_group_message.sender, err),
                }
            }
            let channelId = inner.as_ref().map(|i| i.channelId).unwrap_or(0);
            let message_type = inner.as_ref().map(|i| {
                i.message_type
                    | match &i.message {
                        firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(p) => p.message_type,
                        _ => 0,
                    }
            }).unwrap_or(0);

            if message_type & firefly_protos::MESSAGE_TYPE_HISTORY_KEYS != 0 {
                let raw_keys_bytes = if let Some(inner_msg) = inner.as_ref() {
                    match &inner_msg.message {
                        firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(p) => {
                            if let Ok(raw) = hex::decode(p.text.as_bytes()) {
                                Some(raw)
                            } else if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(p.text.as_bytes()) {
                                Some(raw)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                } else {
                    None
                };

                let keys_payload = raw_keys_bytes
                    .as_deref()
                    .and_then(|raw| deserialize_proto::<firefly::GroupHistoryKeysPayload>(raw).ok())
                    .or_else(|| {
                        deserialize_proto::<firefly::GroupHistoryKeysPayload>(&encrypted_group_message.message).ok()
                    });

                if let Some(keys_payload) = keys_payload {
                    for key in keys_payload.keys {
                        if key.group_id != groupId { continue; }
                        if let Err(err) = history_keys_store
                            .save_key_from(
                                groupId,
                                key.start_msg_id,
                                key.end_msg_id,
                                &key.unencrypted_hash,
                                &key.key,
                                &key.nonce,
                                &encrypted_group_message.sender,
                            )
                            .await
                        {
                            log::error!("failed to save history chunk key: {:?}", err);
                        } else {
                            log::info!(
                                "saved history chunk key: group={}, range=[{}-{}]",
                                groupId,
                                key.start_msg_id,
                                key.end_msg_id
                            );
                        }
                    }
                }
            }

            if message_type & firefly_protos::MESSAGE_TYPE_HISTORY_KEYS != 0 {
                callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal { group_id: groupId, signal_type: 5, request_id: 0, chunk_id: 0, username: encrypted_group_message.sender.clone() }).await;
            }
            group_message_store
                .add(
                    msg.id,
                    msg.groupId,
                    channelId,
                    epoch,
                    &encrypted_group_message.sender,
                    &encrypted_group_message.message,
                    message_type,
                )
                .await?;
            let pin_target = inner.as_ref().and_then(|i| match &i.message { firefly::mod_GroupMessageInner::OneOfmessage::pinUpdate(update) => Some(update.message_id), _ => None });
            let message = crate::db::group_messages::GroupMessage {
                id: msg.id,
                group_id: groupId,
                by: encrypted_group_message.sender,
                message: encrypted_group_message.message,
                channel_id: channelId,
                epoch,
                message_type,
            };

            log::info!(
                "processed group message: id: {}, by: {}, len: {}, message_epoch: {}, group_epoch: {}, message_type: {}",
                message.id,
                message.by,
                message.message.len(),
                msg.epoch,
                epoch,
                message_type,
            );
            if let Some(target_id) = pin_target {
                if let Some(target)=group_message_store.get_message(groupId,target_id).await? {
                    if group.can_see_message(target.channel_id).await? { callbacks.on_group_message_updated(target).await; }
                }
            }
            if message_type & firefly_protos::MESSAGE_TYPE_HIDDEN == 0 {
                let message=group_message_store.get_message(groupId,message.id).await?.unwrap_or(message);
                callbacks.on_group_message(message).await;
                callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal{group_id:groupId,signal_type:6,request_id:0,chunk_id:0,username:callbacks.name().to_string()}).await;
            }
        }
        crate::group::FireflyMlsReceivedMessage::Commit => {
            remember_applied_commit(key_value_store, groupId, epoch as u64, &msg.message).await;
            // Confirms the commit to the server: it may no longer be withdrawn. Ids are server
            // microsecond times; the server counts commits older than a week as confirmed anyway.
            let week_us = 7 * 24 * 60 * 60 * 1_000_000u64;
            let recent = get_current_timestamp_microseconds_since_epoch().saturating_sub(msg.id) < week_us;
            if let (Some(made_in), true) = (commit_epoch, recent) {
                reports.send(callbacks, groupId, msg.id, made_in as u32, firefly_core::COMMIT_APPLIED);
            }
            group_message_store
                .update_cursor(msg.id, msg.groupId, epoch)
                .await?;
            callbacks.on_group_updated(groupId).await;
            sync_group_members(&group, key_value_store, callbacks).await;
            // Someone joined, left or changed role while the owner wasn't the one committing.
            reconcile_private_channels(
                &group,
                firefly_mls_client,
                group_info_store,
                group_message_store,
                key_value_store,
                callbacks,
            )
            .await;
        }
        _ => {
            group_message_store
                .update_cursor(msg.id, msg.groupId, epoch)
                .await?;
        }
    }

    Ok(())
}

/// Tells the server which hash this device got for a direct message; the server marks the
/// message verified when it equals the one the sender uploaded.
async fn send_user_message_ack(sender: &Sender<Bytes>, msg: &firefly::UserMessage<'_>, hash_value: u64) {
    let ack = firefly::ClientMessage {
        message: firefly::mod_ClientMessage::OneOfmessage::verifiedUserMessage(
            firefly::UserMessage {
                id: msg.id,
                toId: msg.toId,
                fromId: msg.fromId,
                hashValue: hash_value,
                ..Default::default() // other fields are not important
            },
        ),
    };
    match serialize_proto(&ack) {
        Ok(payload) => {
            sender.send(payload).await.ok();
        }
        Err(err) => log::warn!("failed to serialize the ack for message {}: {}", msg.id, err),
    }
}

async fn on_user_message(
    msg: &firefly::UserMessage<'_>,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    key_stores: &Arc<FfiKeyStores>,
    key_value_store: &KeyValueStore,
    sender: Sender<Bytes>,
) -> anyhow::Result<()> {
    if let Err(err) = key_value_store
        .update_last_received_message_id(msg.id)
        .await
    {
        log::error!("failed to update last received message id: {}", err);
    }

    let from = msg.fromUsername.clone();
    let fromDeviceId = msg.fromDeviceId as u8;
    let address = ProtocolAddress::new(from.clone().into_owned(), fromDeviceId.try_into()?);
    // The sync cursor is already past this message, so a transient failure would lose it for good.
    // A locked database fails before the session state is written, so decrypting again is safe.
    let mut delay = Duration::from_millis(50);
    let mut attempt = 1;
    let decrypted = loop {
        match key_stores
            .decrypt(address.clone(), msg.text.clone().into_owned(), msg.type_pb as u8)
            .await
        {
            Ok(d) => break d,
            Err(err) if attempt < 4 && err.to_string().contains("database is locked") => {
                log::warn!("decrypt from {} hit a locked database, retrying (attempt {})", address, attempt);
                crate::rt::sleep(delay).await;
                delay *= 3;
                attempt += 1;
            }
            Err(err) => {
                log::error!("failed to decrypt message: {}", err);
                return Err(anyhow::anyhow!(err));
            }
        }
    };

    let hash_value = firefly_protos::message_hash(&decrypted);

    // The sender's hash (0 from older clients and the server's offline copies before it kept
    // them) must match what was decrypted. A message whose hash doesn't could never be verified
    // if reported, so it is never shown; the ack tells the server it didn't match.
    if msg.hashValue != 0 && hash_value != msg.hashValue {
        log::warn!(
            "message {} from {}: hash does not match its content (expected {}, got {}), dropping it",
            msg.id,
            msg.fromUsername,
            msg.hashValue,
            hash_value
        );
        send_user_message_ack(&sender, msg, hash_value).await;
        return Ok(());
    }

    let my_username = callbacks.name();
    // `settings` is an unauthenticated wire field chosen by the uploader, so only the
    // Signal-authenticated sender decides whether this came from one of our own devices.
    let is_self_msg = from == my_username;
    // Another device of this account is only believed once the user approved it: anyone who can
    // register a device for the account (its token holder, or the server) would otherwise feed
    // this device fake "sent by me" copies, pins and history (see `own_device_trust`).
    let self_trust = if is_self_msg {
        own_device_trust::own_trust(key_value_store, my_username, msg.fromId, fromDeviceId as u32).await
    } else {
        crate::db::own_devices::OwnDeviceTrust::Unknown
    };
    let trusted_self = is_self_msg && self_trust == crate::db::own_devices::OwnDeviceTrust::Trusted;
    if is_self_msg && !trusted_self {
        log::warn!(
            "message {} from own device {} (device {}) that is not trusted: ignoring it",
            msg.id,
            msg.fromId,
            fromDeviceId
        );
        if self_trust == crate::db::own_devices::OwnDeviceTrust::Unknown {
            own_device_trust::prompt(callbacks, msg.toId, msg.fromId, fromDeviceId as u32).await;
        }
    }

    let mut is_dummy = false;
    let mut other_username = from.into_owned();
    let mut final_message = decrypted;
    let mut sent_by_other = true;
    let mut message_type: u32 = 0;

    if let Ok(inner) = deserialize_proto::<firefly::UserMessageInner>(&final_message) {
        let inner_type = inner.message_type | match &inner.message {
            firefly::mod_UserMessageInner::OneOfmessage::messagePayload(p) => p.message_type,
            _ => 0,
        };
        message_type |= inner_type;
        match inner.message {
            firefly::mod_UserMessageInner::OneOfmessage::None => {
                is_dummy = true;
            }
            firefly::mod_UserMessageInner::OneOfmessage::selfMessage(self_msg) => {
                if trusted_self {
                    other_username = self_msg.to.into_owned();
                    final_message = self_msg.inner.into_owned();
                    sent_by_other = false;

                    if let Ok(inner_inner) =
                        deserialize_proto::<firefly::UserMessageInner>(&final_message)
                    {
                        let inner_inner_type = inner_inner.message_type | match &inner_inner.message {
                            firefly::mod_UserMessageInner::OneOfmessage::messagePayload(p) => p.message_type,
                            _ => 0,
                        };
                        message_type |= inner_inner_type;
                        if let firefly::mod_UserMessageInner::OneOfmessage::None =
                            inner_inner.message
                        {
                            is_dummy = true;
                        }
                        if let firefly::mod_UserMessageInner::OneOfmessage::backupKeySync(sync) = inner_inner.message {
                            is_dummy = true;
                            let owned_sync = firefly_protos::firefly::DirectBackupKeySync {
                                version: sync.version,
                                epoch: sync.epoch.into_owned().into(),
                                key: sync.key.into_owned().into(),
                                request_key: sync.request_key,
                                request_id: sync.request_id.into_owned().into(),
                            };
                            callbacks.on_direct_backup_key_sync(owned_sync).await;
                        }
                    }
                    if let Ok(inner_inner) = deserialize_proto::<firefly::UserMessageInner>(&final_message) {
                        if let firefly::mod_UserMessageInner::OneOfmessage::ownDeviceTrust(update) = inner_inner.message {
                            is_dummy = true;
                            own_device_trust::apply_trust_update(key_value_store, callbacks, msg.toId, msg.fromId, &update).await;
                        }
                    }
                } else if is_self_msg {
                    is_dummy = true;
                } else {
                    log::warn!(
                        "ignoring selfMessage from {} device {}: not one of our own devices",
                        msg.fromUsername,
                        fromDeviceId
                    );
                    is_dummy = true;
                }
            }
            // Only inside a selfMessage from a trusted device of this account (above).
            firefly::mod_UserMessageInner::OneOfmessage::ownDeviceTrust(_) => {
                is_dummy = true;
            }
            firefly::mod_UserMessageInner::OneOfmessage::backupKeySync(_) => {
                if !is_self_msg {
                    log::warn!("ignoring backupKeySync from {}: not one of our own devices", msg.fromUsername);
                }
                is_dummy = true;
            }
            _ => {
                if is_self_msg {
                    is_dummy = true;
                }
            }
        }
    } else if is_self_msg {
        is_dummy = true;
    }

    if let Ok(inner) = deserialize_proto::<firefly::UserMessageInner>(&final_message) {
        if let firefly::mod_UserMessageInner::OneOfmessage::directPinSnapshot(secret) = inner.message {
            is_dummy = true;
            // `secret.other` is only trusted from our own devices; a peer can only
            // publish a snapshot for its own conversation with us.
            let conversation_peer = if is_self_msg {
                secret.other.to_string()
            } else {
                other_username.clone()
            };
            if is_self_msg && !trusted_self {
                log::warn!("ignoring direct pin snapshot from an untrusted own device {}", msg.fromId);
            } else {
            callbacks
                .on_direct_pin_snapshot(
                    conversation_peer,
                    firefly::DirectPinSnapshotSecret {
                        version: secret.version,
                        other: secret.other.into_owned().into(),
                        snapshot_id: secret.snapshot_id.into_owned().into(),
                        key: secret.key.into_owned().into(),
                        ciphertext_hash: secret.ciphertext_hash.into_owned().into(),
                        message_count: secret.message_count,
                    },
                )
                .await;
            }
        }
    }

    if let Ok(inner) = deserialize_proto::<firefly::UserMessageInner>(&final_message) {
        if let firefly::mod_UserMessageInner::OneOfmessage::directHistory(page) = inner.message {
            is_dummy = true;
            // Only our own devices hold our history; anyone else could forge it, and so could a
            // device of this account the user never approved.
            if trusted_self {
                let other = page.other.to_string();
                callbacks
                    .on_direct_history_page(crate::callbacks::DirectHistoryPage {
                        request_id: page.request_id,
                        messages: page
                            .messages
                            .into_iter()
                            .map(|record| crate::db::messages::UserMessage {
                                id: record.id,
                                other: other.clone(),
                                message: record.message.into_owned(),
                                sent_by_other: record.sent_by_other,
                                message_type: record.message_type,
                            })
                            .collect(),
                        other,
                        has_more: page.has_more,
                    })
                    .await;
            } else {
                log::warn!("ignoring direct history from {}: not one of our own devices", msg.fromUsername);
            }
        }
    }

    if !is_dummy {
        callbacks
            .on_message(crate::db::messages::UserMessage {
                id: msg.id,
                other: other_username,
                message: final_message,
                sent_by_other,
                message_type,
            })
            .await;
    }

    send_user_message_ack(&sender, msg, hash_value).await;

    if msg.type_pb == 3 && !is_dummy {
        log::info!(
            "Received prekey message from {} device {}. Replying with a dummy message to accept it.",
            msg.fromUsername,
            msg.fromDeviceId
        );

        let dummy_inner = firefly::UserMessageInner {
            message: firefly::mod_UserMessageInner::OneOfmessage::None,
            nonce: rng().next_u32(),
            message_type: 0,
        };

        match serialize_proto(&dummy_inner) {
            Ok(dummy_bytes_raw) => {
                let dummy_bytes = dummy_bytes_raw.to_vec();
                let recipient_address = ProtocolAddress::new(
                    msg.fromUsername.clone().into_owned(),
                    fromDeviceId.try_into()?,
                );

                match key_stores
                    .encrypt(recipient_address, dummy_bytes.clone())
                    .await
                {
                    Ok(cipher) => {
                        let hash_value = firefly_protos::message_hash(&dummy_bytes);

                        let dummy_msg = firefly::UserMessage {
                            id: get_current_timestamp_microseconds_since_epoch(),
                            toId: msg.fromId,
                            fromId: msg.toId,
                            text: cipher.cipher_text.into(),
                            type_pb: cipher.ty as u32,
                            // An automatic reply, not the user accepting the sender's request.
                            settings: firefly_protos::USER_MESSAGE_SETTINGS_PROTOCOL,
                            fromUsername: Default::default(),
                            fromDeviceId: Default::default(),
                            hashValue: hash_value,
                        };

                        let mut message_entries = firefly::UploadUserMessage::default();
                        message_entries.messages.push(dummy_msg);

                        let client_msg = firefly::ClientMessage {
                            message: firefly::mod_ClientMessage::OneOfmessage::request(
                                firefly::Request {
                                    id: 0,
                                    payload: firefly::mod_Request::OneOfpayload::uploadUserMessage(
                                        message_entries,
                                    ),
                                },
                            ),
                        };

                        match serialize_proto(&client_msg) {
                            Ok(payload) => {
                                if let Err(e) = sender.send(payload).await {
                                    log::error!("failed to send dummy accept message: {}", e);
                                } else {
                                    log::info!(
                                        "successfully sent dummy accept message to {}",
                                        msg.fromUsername
                                    );
                                }
                            }
                            Err(e) => {
                                log::error!(
                                    "failed to serialize client message for dummy reply: {}",
                                    e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("failed to encrypt dummy accept message: {}", e);
                    }
                }
            }
            Err(e) => {
                log::error!("failed to serialize dummy accept message: {}", e);
            }
        }
    }

    Ok(())
}

/// Shared authorization gate for re-adds the (untrusted) server asks us to perform, used by both
/// the polled `/group/reAdds` path and the pushed `groupReAddRequests` path. See
/// [`FfiMlsGroup::re_add_decision`]. On an explicit refusal (the user was kicked or left) the
/// request is deleted on the server; with no local record it is left for another member's client.
async fn authorize_server_re_add(
    group: &FfiMlsGroup,
    request: &firefly::GroupReAddRequest<'_>,
    firefly_base_url: &str,
    token: Option<&str>,
    my_address_id: u64,
) -> ReAddDecision {
    let decision = group.re_add_decision(&request.username).await;
    match decision {
        ReAddDecision::Refused => {
            log::warn!(
                "[re_add] Refusing and deleting reAdd request for {} (address {}) in group {}: last departure was not a stale-device cleanup",
                request.username, request.address_id, request.group_id
            );
            if let Some(token) = token {
                let _ = HTTP_CLIENT
                    .delete(format!(
                        "{}/group/reAdd?groupId={}&address={}&myAddress={}",
                        firefly_base_url, request.group_id, request.address_id, my_address_id,
                    ))
                    .bearer_auth(token)
                    .send()
                    .await;
            }
        }
        ReAddDecision::NoRecord => {
            log::warn!(
                "[re_add] Skipping reAdd request for {} (address {}) in group {}: not a member and no recorded stale departure",
                request.username, request.address_id, request.group_id
            );
        }
        ReAddDecision::AllowedMember | ReAddDecision::AllowedStaleDeparture => {}
    }
    decision
}

async fn re_add_member_internal(
    request: &firefly::GroupReAddRequest<'_>,
    role_id: u32,
    firefly_mls_client: &FfiMlsClient,
    group_info_store: &GroupInfoStore,
    group_message_store: &GroupMessagesStore,
    key_value_store: &KeyValueStore,
    _pending_requests: &PendingRequests,
    _sender: &Sender<Bytes>,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    firefly_base_url: &str,
    my_address_id: u64,
) -> anyhow::Result<()> {
    let group_id = request.group_id;
    if request.address_id == my_address_id {
        return Ok(());
    }
    let group_info = group_info_store.get(group_id).await?;
    let group = firefly_mls_client
        .load_group(group_id, group_info.identifier)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;

    let decision = authorize_server_re_add(
        &group,
        request,
        firefly_base_url,
        callbacks.get_access_token().await.as_deref(),
        my_address_id,
    )
    .await;
    if !decision.is_allowed() {
        return Ok(());
    }

    let is_owner = group.is_owner().await.unwrap_or(false);
    if !is_owner {
        // Non-owners wait 1.5s to let the group owner prioritize handling the re-add
        crate::rt::sleep(std::time::Duration::from_millis(1500)).await;
    }

    if let Some(token) = callbacks.get_access_token().await {
        let claim_res = HTTP_CLIENT
            .post(format!(
                "{}/group/reAdd/claim?groupId={}&address={}&myAddress={}",
                firefly_base_url, group_id, request.address_id, my_address_id,
            ))
            .bearer_auth(&token)
            .send()
            .await?;

        if claim_res.status() == reqwest::StatusCode::CONFLICT {
            log::info!(
                "[re_add_member_internal] Contention lost: request for {} (address {}) in group {} already claimed by another member",
                request.username, request.address_id, group_id
            );
            return Ok(());
        }
    }

    let res = group
        .re_add_member(request.username.to_string(), request.address_id)
        .await;

    let id = match res {
        // The full add (every device, plus a role assignment) is only a fallback for a user who
        // passed the gate through a recorded stale departure, i.e. has no device left. For a
        // current member it would add unrequested devices and could reset their role.
        Err(err) if decision == ReAddDecision::AllowedStaleDeparture => {
            log::warn!(
                "[re_add_member_internal] group.re_add_member failed, trying group.add_member: {:?}",
                err
            );
            group.add_member(request.username.to_string(), role_id).await?
        }
        res => res?,
    };
    group_snapshots::record_added_by_me(key_value_store, group_id, &request.username).await;

    group_message_store
        .update_cursor(id, group_id, group.epoch().await as u32)
        .await?;
    sync_group_members(&group, key_value_store, callbacks).await;

    // Delete reAdd request from server
    if let Some(token) = callbacks.get_access_token().await {
        let _ = HTTP_CLIENT
            .delete(format!(
                "{}/group/reAdd?groupId={}&address={}&myAddress={}",
                firefly_base_url, group_id, request.address_id, my_address_id,
            ))
            .bearer_auth(token)
            .send()
            .await;
    }

    callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal{group_id,signal_type:7,request_id:0,chunk_id:0,username:callbacks.name().to_string()}).await;
    Ok(())
}

async fn add_member_internal(
    group_id: u64,
    username: String,
    role_id: u32,
    firefly_mls_client: &FfiMlsClient,
    group_info_store: &GroupInfoStore,
    group_message_store: &GroupMessagesStore,
    key_value_store: &KeyValueStore,
    _pending_requests: &PendingRequests,
    _sender: &Sender<Bytes>,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
) -> anyhow::Result<()> {
    let group_info = group_info_store.get(group_id).await?;
    let group = firefly_mls_client
        .load_group(group_id, group_info.identifier)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;

    let id = group.add_member(username.clone(), role_id).await?;
    group_snapshots::record_added_by_me(key_value_store, group_id, &username).await;

    group_message_store
        .update_cursor(id, group_id, group.epoch().await as u32)
        .await?;
    sync_group_members(&group, key_value_store, callbacks).await;

    callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal{group_id,signal_type:7,request_id:0,chunk_id:0,username:callbacks.name().to_string()}).await;
    Ok(())
}

/// On the owner's devices: commits to each private channel of `parent` what it takes to match
/// the parent (see `private_channels::plan_membership`). Does nothing on other devices or for
/// groups without private channels. Failures are logged; the next change to the parent or the
/// next commit to it tries again.
async fn reconcile_private_channels(
    parent: &FfiMlsGroup,
    firefly_mls_client: &FfiMlsClient,
    group_info_store: &GroupInfoStore,
    group_message_store: &GroupMessagesStore,
    key_value_store: &KeyValueStore,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
) {
    let parent_id = parent.group_id();
    let children = crate::private_channels::children_of(key_value_store, parent_id).await;
    if children.is_empty() || !parent.is_owner().await.unwrap_or(false) {
        return;
    }
    let Some(owner) = firefly_mls_client.username() else {
        return;
    };
    let parent_extension = match parent.extension().await {
        Ok(bytes) => bytes,
        Err(err) => {
            log::warn!("private channels of group {parent_id}: reading its extension failed: {err:#}");
            return;
        }
    };
    let Ok(parent_extension) = firefly_core::extension::FireflyGroupExtensionWrapper::deserialize(&parent_extension) else {
        return;
    };
    let mut parent_users: std::collections::HashSet<String> =
        parent.member_device_addresses().await.into_iter().map(|(_, _, username)| username).collect();
    parent_users.insert(owner.clone());

    for (child_id, channel_id) in children {
        let Ok(info) = group_info_store.get(child_id).await else {
            continue;
        };
        let child = match firefly_mls_client.load_group(child_id, info.identifier).await {
            Ok(child) => child,
            Err(err) => {
                log::warn!("private channel {child_id} of group {parent_id}: loading failed: {err:#}");
                continue;
            }
        };
        let Ok(child_extension) = child.extension().await else {
            continue;
        };
        let Ok(child_extension) = firefly_core::extension::FireflyGroupExtensionWrapper::deserialize(&child_extension) else {
            continue;
        };
        let child_users: std::collections::HashSet<String> =
            child.member_device_addresses().await.into_iter().map(|(_, _, username)| username).collect();
        let plan = crate::private_channels::plan_membership(
            &parent_extension,
            &parent_users,
            channel_id,
            &child_extension,
            &child_users,
            &owner,
        );
        if plan.add.is_empty() && plan.remove.is_empty() {
            continue;
        }
        log::info!("private channel {child_id} of group {parent_id}: adding {:?}, removing {:?}", plan.add, plan.remove);

        for username in plan.remove {
            match child.kick_member(username.clone()).await {
                Ok(commit_id) => {
                    let _ = group_message_store.update_cursor(commit_id, child_id, child.epoch().await as u32).await;
                }
                Err(err) => log::warn!("private channel {child_id}: removing {username} failed: {err:#}"),
            }
        }
        for username in plan.add {
            match child
                .add_member(username.clone(), firefly_core::config::PRIVATE_CHANNEL_BY_ROLE_ROLE_ID)
                .await
            {
                Ok(commit_id) => {
                    group_snapshots::record_added_by_me(key_value_store, child_id, &username).await;
                    let _ = group_message_store.update_cursor(commit_id, child_id, child.epoch().await as u32).await;
                }
                Err(err) => log::warn!("private channel {child_id}: adding {username} failed: {err:#}"),
            }
        }
        sync_group_members(&child, key_value_store, callbacks).await;
        callbacks.on_group_updated(child_id).await;
    }
}

async fn replenish_key_packages_standalone(
    firefly_base_url: &str,
    token: &str,
    address_id: u64,
    device_id: u8,
    count: usize,
    firefly_mls_client: &FfiMlsClient,
    self_group_key_packages_store: &SelfGroupKeyPackageStore,
) -> anyhow::Result<()> {
    if count == 0 {
        return Ok(());
    }
    let mut key_packages = firefly::GroupKeyPackages::default();
    for _ in 0..count {
        let id = (rand::rng().next_u32() % 32000) as i32;
        let key_package = firefly_mls_client
            .generate_key_package()
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        self_group_key_packages_store
            .set(id, &key_package)
            .await?;
        key_packages.packages.push(firefly::GroupKeyPackage {
            id,
            package: key_package.into(),
            address: address_id,
            username: Default::default(),
        });
    }

    let body = serialize_proto(&key_packages)?;

    let url = format!(
        "{}/group/keyPackages?address={}&device_id={}",
        firefly_base_url, address_id, device_id
    );
    let response = HTTP_CLIENT
        .post(url)
        .bearer_auth(token)
        .body(body)
        .send()
        .await?;

    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "unexpected status [{}] {}",
            response.status(),
            response.text().await?
        ));
    }

    log::info!(
        "replenished {} group key packages for address {}",
        count,
        address_id
    );
    Ok(())
}

/// Joins `group_id` from a Welcome, refusing it when that (server-chosen) id is already
/// bound locally to a different MLS group: otherwise a Welcome for an attacker's group
/// would silently replace an existing conversation under the same id.
async fn join_group_bound(
    firefly_mls_client: &FfiMlsClient,
    group_info_store: &GroupInfoStore,
    key_value_store: &KeyValueStore,
    group_id: u64,
    welcome_message: Vec<u8>,
) -> anyhow::Result<Arc<FfiMlsGroup>> {
    let previous = firefly_mls_client.loaded_group(group_id);
    let existing_identifier = match group_info_store
        .get_all()
        .await?
        .into_iter()
        .find(|info| info.id == group_id)
    {
        Some(info) => Some(info.identifier),
        None => match &previous {
            Some(group) => Some(group.group_identifier().await?),
            None => None,
        },
    };

    let (group, adder) = firefly_mls_client
        .join_group_with_adder(group_id, welcome_message)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;

    if let Some(existing_identifier) = existing_identifier {
        let joined_identifier = group.group_identifier().await?;
        if joined_identifier != existing_identifier {
            firefly_mls_client.restore_loaded_group(group_id, previous);
            log::error!(
                "refusing invite for group {}: Welcome is for a different MLS group than the local one",
                group_id
            );
            return Err(anyhow::anyhow!(
                "group id {} is already bound to a different MLS group",
                group_id
            ));
        }
    }

    // Only the member who added this device may hand it the group's recent history.
    if let Err(err) = group_snapshots::record_join_handoff(key_value_store, group_id, adder.as_deref()).await {
        log::warn!("could not record who added this device to group {group_id}: {err:#}");
    }

    Ok(group)
}

async fn join_group_internal(
    invite: &firefly::GroupInvite<'_>,
    token: &str,
    _address_id: u64,
    _device_id: u8,
    firefly_base_url: &str,
    firefly_mls_client: &FfiMlsClient,
    group_info_store: &GroupInfoStore,
    group_message_store: &GroupMessagesStore,
    key_value_store: &KeyValueStore,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
) -> anyhow::Result<()> {
    let group_id = invite.groupId;
    let group = join_group_bound(
        firefly_mls_client,
        group_info_store,
        key_value_store,
        group_id,
        invite.welcomeMessage.to_vec(),
    )
    .await?;

    log::info!("joined group from invite: {}", invite.groupId);
    // The group state now comes from the Welcome, not from commits this device applied.
    forget_applied_commit(key_value_store, group_id).await;
    group.save().await.map_err(|e| anyhow::anyhow!(e))?;

    let url = format!("{}/group?id={}", firefly_base_url, group_id);
    let response = HTTP_CLIENT.get(url).bearer_auth(token).send().await?;

    if response.status().is_success() {
        let body = response.bytes().await?;
        let info = deserialize_proto::<firefly::Group>(&body)?;
        group_info_store
            .set(
                group_id,
                info.name.to_string(),
                info.description.to_string(),
                group
                    .group_identifier()
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?,
            )
            .await?;
        if info.parent_group_id != 0 {
            let link = crate::private_channels::PrivateChannelLink {
                parent_group_id: info.parent_group_id,
                channel_id: info.parent_channel_id,
            };
            if let Err(err) = crate::private_channels::record_links(key_value_store, [(group_id, link)]).await {
                log::warn!("failed to record private channel {group_id} of group {}: {err:#}", info.parent_group_id);
            }
        }

        group_message_store
            .update_cursor(invite.commitId, group_id, group.epoch().await as u32)
            .await?;
    }

    let member_url = format!(
        "{}/group/member?groupId={}&address={}",
        firefly_base_url, group_id, _address_id
    );
    let update = firefly::GroupMemberUpdate {
        group_id,
        last_epoch: group.epoch().await as u32,
        last_message_seen: invite.commitId,
    };
    if let Ok(body) = serialize_proto(&update) {
        let _ = HTTP_CLIENT
            .post(member_url)
            .bearer_auth(token)
            .body(body)
            .send()
            .await;
    }

    sync_group_members(&group, key_value_store, callbacks).await;
    callbacks.on_group_joined(group_id).await;

    Ok(())
}

/// Drops all local key material, plaintext and info of a group, not just its info row, so a
/// seized device can't decrypt or read anything from a group it left or that was deleted.
async fn forget_group_locally(
    group_info_store: &GroupInfoStore,
    group_messages_store: &GroupMessagesStore,
    group_id: u64,
) -> anyhow::Result<()> {
    let identifier = group_info_store
        .get(group_id)
        .await
        .map(|info| info.identifier)
        .unwrap_or_default();
    crate::db::group_stores::GroupStateStore::new(group_info_store.pool())
        .await?
        .purge_group_local_state_with_id(group_id, &identifier)
        .await?;
    group_info_store.delete(group_id).await?;
    group_messages_store.delete_by_group_id(group_id).await?;
    Ok(())
}

/// `(group, username)` asked to leave. This user's own devices drop the group; a device that may
/// remove the user commits their removal. Several members may try at once: one commit lands and
/// the others find the user already gone, or fail on the stale epoch and leave it to the winner.
/// Whether the server still holds `username`'s leave request for `group_id`. It deletes a request
/// as soon as the user is out of the roster, so a request another device (often another of our
/// own) already carried out is gone. Unknown (server unreachable, older server) counts as still
/// pending, as before.
async fn leave_request_pending(
    firefly_base_url: &str,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    group_id: u64,
    username: &str,
) -> bool {
    let Some(token) = callbacks.get_access_token().await else { return true };
    let Ok(resp) = HTTP_CLIENT
        .get(format!("{firefly_base_url}/group/leaves"))
        .bearer_auth(token)
        .send()
        .await
    else {
        return true;
    };
    if !resp.status().is_success() {
        return true;
    }
    let Ok(bytes) = resp.bytes().await else { return true };
    let Ok(requests) = deserialize_proto::<firefly::GroupLeaveRequests<'_>>(&bytes) else { return true };
    requests.requests.iter().any(|r| r.group_id == group_id && r.username == username)
}

async fn handle_group_leave_requests(
    requests: Vec<(u64, String)>,
    firefly_mls_client: &Arc<FfiMlsClient>,
    group_info_store: &GroupInfoStore,
    group_messages_store: &GroupMessagesStore,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    firefly_base_url: &str,
) {
    let me = firefly_mls_client.username();
    for (group_id, username) in requests {
        let Ok(info) = group_info_store.get(group_id).await else {
            continue;
        };
        if me.as_deref() == Some(username.as_str()) {
            log::info!("left group {group_id} on another device");
            if let Err(err) = forget_group_locally(group_info_store, group_messages_store, group_id).await {
                log::warn!("could not drop group {group_id} after leaving it: {err}");
            }
            callbacks.on_group_updated(group_id).await;
            continue;
        }
        // Spread the members who could commit this out, so usually only one does.
        let jitter_ms = rand::rng().next_u32() as u64 % 2_000;
        crate::rt::sleep(Duration::from_millis(jitter_ms)).await;
        let group = match firefly_mls_client.load_group(group_id, info.identifier).await {
            Ok(group) => group,
            Err(err) => {
                log::warn!("could not load group {group_id} for a leave request: {err:?}");
                continue;
            }
        };
        if !group.member_device_addresses().await.iter().any(|(_, _, u)| *u == username) {
            continue;
        }
        // During the jitter another member (or another of our own devices) may have removed them
        // and someone may have added them back: a stale request must not remove them again.
        if !leave_request_pending(firefly_base_url, callbacks, group_id, &username).await {
            log::info!("leave request of {username} in group {group_id} was already carried out");
            continue;
        }
        match group.kick_member(username.clone()).await {
            Ok(id) => {
                log::info!("removed {username} from group {group_id}: they left");
                let _ = group_messages_store
                    .update_cursor(id, group_id, group.epoch().await as u32)
                    .await;
                callbacks.on_group_updated(group_id).await;
            }
            // No permission to remove them, or another member's commit landed first.
            Err(err) => log::info!("did not remove {username} from group {group_id}: {err}"),
        }
    }
}

async fn on_server_message(
    msg: firefly::ServerMessage<'_>,
    pending_requests: &PendingRequests,
    key_stores: &Arc<FfiKeyStores>,
    callbacks: &Arc<dyn FireflyWsClientCallback>,
    key_value_store: &KeyValueStore,
    firefly_mls_client: &Arc<FfiMlsClient>,
    group_info_store: &GroupInfoStore,
    group_message_store: &GroupMessagesStore,
    history_keys_store: &HistoryKeysStore,
    sender: Sender<Bytes>,
    address_id: u64,
    device_id: u8,
    firefly_base_url: &str,
    group_activity: &AtomicBool,
) -> anyhow::Result<()> {
    if matches!(
        msg.message,
        firefly::mod_ServerMessage::OneOfmessage::groupMessage(_)
            | firefly::mod_ServerMessage::OneOfmessage::groupMessages(_)
            | firefly::mod_ServerMessage::OneOfmessage::groupCommits(_)
    ) {
        group_activity.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    match msg.message {
        firefly::mod_ServerMessage::OneOfmessage::userMessage(user_message) => {
            log::info!(
                "from server user message: id: {}, from: {}, fromId: {}, fromDeviceId: {}, payload_ty: {}, payload_len: {}",
                user_message.id,
                user_message.fromUsername,
                user_message.fromId,
                user_message.fromDeviceId,
                user_message.text.len(),
                user_message.type_pb,
            );

            on_user_message(
                &user_message,
                callbacks,
                key_stores,
                key_value_store,
                sender,
            )
            .await?;
        }
        firefly::mod_ServerMessage::OneOfmessage::groupMessage(group_message) => {
            log::info!(
                "from server group message: id: {}, groupId: {}, payload_len: {}, epoch: {}",
                group_message.id,
                group_message.groupId,
                group_message.message.len(),
                group_message.epoch,
            );
            if let Err(err) = on_group_message(
                &group_message,
                firefly_mls_client,
                group_info_store,
                group_message_store,
                history_keys_store,
                key_value_store,
                callbacks,
                false,
                &CommitReports::new(firefly_base_url, address_id),
            )
            .await
            {
                log::error!(
                    "failed to process group message {}: {:?}",
                    group_message.id,
                    err
                );
            }
            let _ = key_value_store
                .update_last_received_message_id(group_message.id)
                .await;
        }
        firefly::mod_ServerMessage::OneOfmessage::response(response) => {
            if let Some(tx) = pending_requests.lock().unwrap().remove(&response.id) {
                let bytes = serialize_proto(&response)?;
                if tx.send(bytes).is_err() {
                    log::warn!("failed to send response");
                }
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::groupMessages(messages) => {
            // The server only sends commit bundles this way (re-pushed on reconnect), so ones at
            // the current epoch were already applied and are skipped.
            for group_message in messages.messages {
                if let Err(err) = on_group_message(
                    &group_message,
                    firefly_mls_client,
                    group_info_store,
                    group_message_store,
                    history_keys_store,
                    key_value_store,
                    callbacks,
                    true,
                    &CommitReports::new(firefly_base_url, address_id),
                )
                .await
                {
                    log::error!(
                        "failed to process group message {}: {:?}",
                        group_message.id,
                        err
                    );
                }
                let _ = key_value_store
                    .update_last_received_message_id(group_message.id)
                    .await;
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::groupInvite(invite) => {
            log::info!("received group invite for group {}", invite.groupId);

            let token = callbacks
                .get_access_token()
                .await
                .context("token not found")?;

            if let Err(err) = join_group_internal(
                &invite,
                &token,
                address_id,
                device_id,
                firefly_base_url,
                firefly_mls_client,
                group_info_store,
                group_message_store,
                key_value_store,
                callbacks,
            )
            .await
            {
                log::error!("failed to join group via invite: {:?}", err);
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::groupCommits(commits) => {
            for commit in commits.commits {
                let msg = firefly::GroupMessage {
                    id: commit.id,
                    groupId: commit.groupId,
                    message: commit.commit,
                    epoch: commit.epoch,
                    hashValue: 0,
                };
                if let Err(err) = on_group_message(
                    &msg,
                    firefly_mls_client,
                    group_info_store,
                    group_message_store,
                    history_keys_store,
                    key_value_store,
                    callbacks,
                    true,
                    &CommitReports::new(firefly_base_url, address_id),
                )
                .await
                {
                    log::error!("failed to process group commit {}: {:?}", commit.id, err);
                }
                let _ = key_value_store
                    .update_last_received_message_id(commit.id)
                    .await;
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::groupReAddRequests(requests) => {
            for request in requests.requests {
                log::info!(
                    "received re-add request for group {} user {} address {}",
                    request.group_id,
                    request.username,
                    request.address_id
                );
                let req_owned = firefly::GroupReAddRequest {
                    group_id: request.group_id,
                    username: request.username.to_string().into(),
                    address_id: request.address_id,
                };
                let mls = firefly_mls_client.clone();
                let gis = group_info_store.clone();
                let gms = group_message_store.clone();
                let kvs = key_value_store.clone();
                let pr = pending_requests.clone();
                let snd = sender.clone();
                let cb = callbacks.clone();
                let base_url = firefly_base_url.to_string();
                crate::rt::spawn(async move {
                    if let Err(err) = re_add_member_internal(
                        &req_owned,
                        0,
                        &mls,
                        &gis,
                        &gms,
                        &kvs,
                        &pr,
                        &snd,
                        &cb,
                        &base_url,
                        address_id,
                    )
                    .await
                    {
                        log::error!("failed to re-add member: {:?}", err);
                    }
                });
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::groupJoinRequests(requests) => {
            for request in requests.requests {
                log::info!(
                    "received join request for group {} user {}",
                    request.group_id,
                    request.username
                );
                let group_id = request.group_id;
                let username = request.username.to_string();
                let mls = firefly_mls_client.clone();
                let gis = group_info_store.clone();
                let gms = group_message_store.clone();
                let kvs = key_value_store.clone();
                let pr = pending_requests.clone();
                let snd = sender.clone();
                let cb = callbacks.clone();
                crate::rt::spawn(async move {
                    if let Err(err) = add_member_internal(
                        group_id,
                        username,
                        0,
                        &mls,
                        &gis,
                        &gms,
                        &kvs,
                        &pr,
                        &snd,
                        &cb,
                    )
                    .await
                    {
                        log::error!("failed to process join request: {:?}", err);
                    }
                });
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::callSignal(signal) => {
            log::info!(
                "received call signal type {:?} from {} for {}",
                signal.type_pb,
                signal.sender_username,
                signal.receiver_username
            );
            let ffi_signal = crate::callbacks::CallSignal {
                call_id: signal.call_id,
                sender_username: signal.sender_username.to_string(),
                receiver_username: signal.receiver_username.to_string(),
                signal_type: signal.type_pb as i32,
                sdp: signal.sdp.to_string(),
                candidate: signal.candidate.to_string(),
                sdp_m_line_index: signal.sdp_m_line_index,
                sdp_mid: signal.sdp_mid.to_string(),
                sender_device_id: signal.sender_device_id,
                reject_reason: signal.reject_reason as i32,
            };
            callbacks.on_call_signal(ffi_signal).await;
        }
        firefly::mod_ServerMessage::OneOfmessage::groupMeetingSignal(signal) => {
            log::info!(
                "received group meeting signal type {:?} from {} for group {}",
                signal.type_pb,
                signal.username,
                signal.group_id
            );
            let ffi_signal = crate::callbacks::GroupMeetingSignal {
                group_id: signal.group_id,
                channel_id: signal.channel_id,
                session_id: signal.session_id,
                signal_type: signal.type_pb as i32,
                username: signal.username.to_string(),
                cf_meeting_id: signal.cf_meeting_id.to_string(),
            };
            callbacks.on_group_meeting_signal(ffi_signal).await;
        }
        firefly::mod_ServerMessage::OneOfmessage::readUserMessagesUpto(read_upto) => {
            log::info!(
                "received readUserMessagesUpto: other: {}, upto: {}",
                read_upto.other,
                read_upto.uptoMessageId
            );
            let ffi_read = crate::callbacks::ReadUserMessagesUpto {
                other: read_upto.other.to_string(),
                upto_message_id: read_upto.uptoMessageId,
            };
            callbacks.on_read_user_messages_upto(ffi_read).await;
        }
        firefly::mod_ServerMessage::OneOfmessage::groupHistorySignal(signal) => {
            log::info!(
                "received group history signal: group_id={}, signal_type={:?}, request_id={}, chunk_id={}, username={}",
                signal.group_id,
                signal.type_pb,
                signal.request_id,
                signal.chunk_id,
                signal.username,
            );
            let s = crate::callbacks::GroupHistorySignal {
                group_id: signal.group_id,
                signal_type: signal.type_pb as i32,
                request_id: signal.request_id,
                chunk_id: signal.chunk_id,
                username: signal.username.to_string(),
            };
            callbacks.on_group_history_signal(s).await;
        }
        firefly::mod_ServerMessage::OneOfmessage::directHistoryRequest(request) => {
            log::info!(
                "direct history request {} for {} before {} from device {}",
                request.request_id,
                request.other,
                request.before_id,
                request.requester_address
            );
            if request.requester_address != address_id {
                let request = crate::callbacks::DirectHistoryRequest {
                    request_id: request.request_id,
                    other: request.other.to_string(),
                    before_id: request.before_id,
                    limit: request.limit,
                    requester_address: request.requester_address,
                    requester_device_id: request.requester_device_id,
                };
                // Only a device the user approved gets the account's history; another one waits
                // here until the user decides (`trust_own_device` answers it then).
                match own_device_trust::own_trust_to_share(
                    key_value_store,
                    callbacks.name(),
                    request.requester_address,
                    request.requester_device_id,
                )
                .await
                {
                    crate::db::own_devices::OwnDeviceTrust::Trusted => {
                        callbacks.on_direct_history_request(request).await;
                    }
                    crate::db::own_devices::OwnDeviceTrust::Rejected => {
                        log::warn!("not answering direct history request of rejected device {}", request.requester_address);
                    }
                    crate::db::own_devices::OwnDeviceTrust::Unknown => {
                        let (requester, device) = (request.requester_address, request.requester_device_id);
                        own_device_trust::hold_history_request(address_id, request);
                        own_device_trust::prompt(callbacks, address_id, requester, device).await;
                    }
                }
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::groupLeaveRequests(requests) => {
            let requests: Vec<(u64, String)> = requests
                .requests
                .into_iter()
                .map(|r| (r.group_id, r.username.into_owned()))
                .collect();
            let mls = firefly_mls_client.clone();
            let gis = group_info_store.clone();
            let gms = group_message_store.clone();
            let cb = callbacks.clone();
            let base_url = firefly_base_url.to_string();
            crate::rt::spawn(async move {
                handle_group_leave_requests(requests, &mls, &gis, &gms, &cb, &base_url).await;
            });
        }
        firefly::mod_ServerMessage::OneOfmessage::groupUpdated(update) => {
            if let Ok(info) = group_info_store.get(update.group_id).await {
                if info.name != update.name || info.description != update.description {
                    group_info_store
                        .set(
                            update.group_id,
                            update.name.into_owned(),
                            update.description.into_owned(),
                            info.identifier,
                        )
                        .await?;
                }
                callbacks.on_group_updated(update.group_id).await;
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::groupCommitWithdrawn(withdrawn) => {
            if let Err(err) = on_group_commit_withdrawn(
                &withdrawn,
                firefly_mls_client,
                group_info_store,
                key_value_store,
                callbacks,
                &CommitReports::new(firefly_base_url, address_id),
            )
            .await
            {
                log::warn!("handling a withdrawn commit failed: {err:#}");
            }
        }
        firefly::mod_ServerMessage::OneOfmessage::pong(_pong_bytes) => {}
        firefly::mod_ServerMessage::OneOfmessage::ping(_ping_bytes) => {}
        _ => return Err(anyhow::anyhow!("unhandled server message")),
    };
    Ok(())
}

pub struct FfiConversation {
    pub other: String,
    pub settings: u64,
}

const GROUP_INFOS_CACHE_KEY: &str = "group_infos_cache";

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedGroupInfo {
    id: u64,
    name: String,
    description: String,
    pending: bool,
    owner: String,
    #[serde(default)]
    parent_group_id: u64,
    #[serde(default)]
    parent_channel_id: u32,
}

pub struct FfiGroupInfo {
    pub id: u64,
    pub name: String,
    pub description: String,
    pub pending: bool,
    pub owner: String,
    pub has_local_state: bool,
    /// For the group behind a private channel: the group it is a channel of, and the channel's
    /// id there. 0 for ordinary groups. Apps show these inside their parent, not as groups.
    pub parent_group_id: u64,
    pub parent_channel_id: u32,
}

/// What `create_private_channel` made.
pub struct FfiPrivateChannel {
    pub group_id: u64,
    pub channel_id: u32,
    /// Members that could not be added (e.g. no key packages yet); the owner can add them later.
    pub failed_members: Vec<String>,
}

#[derive(Clone)]
pub struct FfiFireflyWsClient {
    inner: Arc<FireflyWsClient>,
}

impl FfiFireflyWsClient {
    pub fn set_cdn_url(&self, url: String) { self.inner.set_cdn_url(url); }
    pub async fn set_direct_message_pin(&self, other:String, message_id:u64, pinned:bool)->anyhow::Result<()> {let name=self.inner.callbacks.name().to_string();CURRENT_CLIENT.scope(name,self.inner.set_direct_message_pin(other,message_id,pinned)).await}

    pub async fn send_backup_key_sync(&self, sync: firefly_protos::firefly::DirectBackupKeySync<'static>) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, self.inner.send_backup_key_sync(sync)).await
    }
    pub async fn request_group_history(&self, group: u64, start: u64, end: u64) -> anyhow::Result<()> { self.inner.request_group_history(group, start, end).await.map(|_| ()) }
    /// Device addresses of the group's other members (its MLS roster, without this device).
    pub async fn group_member_devices(&self, group_id: u64) -> anyhow::Result<Vec<u64>> {
        Ok(self
            .inner
            .get_mls_group(group_id)
            .await?
            .member_device_addresses()
            .await
            .into_iter()
            .map(|(address_id, _, _)| address_id)
            .collect())
    }
    /// Signs a device proof `payload` with this device's MLS signature key for the group. The
    /// payload must start with `firefly_core::DEVICE_PROOF_PREFIX`; anything else is refused.
    /// `credential` in the result is the device's leaf key in the group.
    pub async fn sign_device_proof(&self, group_id: u64, payload: &[u8]) -> anyhow::Result<firefly_core::DeviceProof> {
        anyhow::ensure!(firefly_core::device_proof::has_prefix(payload), "device proof payload must start with the device proof prefix");
        let identity = self.inner.ensure_mls_client_initialized().await?.identity();
        self.inner.get_mls_group(group_id).await?.sign_device_proof(&identity, payload).await
    }
    /// Whether `signature` over the device proof `payload` was made by the device whose leaf key
    /// is `credential`, a leaf of `username` in the group's current roster (as this device has
    /// it). Errs only when the group can't be loaded.
    pub async fn verify_device_proof(&self, group_id: u64, username: &str, credential: &[u8], payload: &[u8], signature: &[u8]) -> anyhow::Result<bool> {
        Ok(self.inner.get_mls_group(group_id).await?.verify_device_proof(username, credential, payload, signature).await)
    }
    pub async fn remove_gone_devices_from_groups(&self, force: bool) -> anyhow::Result<usize> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, self.inner.remove_gone_devices_from_groups(force)).await
    }
    pub async fn request_direct_history(&self, other: &str, before_id: u64, limit: u32) -> anyhow::Result<(u64, u32)> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, self.inner.request_direct_history(other, before_id, limit)).await
    }
    pub async fn send_direct_history_page(&self, request: &crate::callbacks::DirectHistoryRequest, messages: &[crate::db::messages::UserMessage], has_more: bool) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, self.inner.send_direct_history_page(request, messages, has_more)).await
    }
    /// See [`FireflyWsClient::trust_own_device`].
    pub async fn trust_own_device(&self, address_id: u64, device_id: u32) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, self.inner.trust_own_device(address_id, device_id)).await
    }
    /// See [`FireflyWsClient::reject_own_device`].
    pub async fn reject_own_device(&self, address_id: u64, device_id: u32) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, self.inner.reject_own_device(address_id, device_id)).await
    }
    pub async fn own_device_trust(&self, address_id: u64, device_id: u32) -> crate::db::own_devices::OwnDeviceTrust {
        self.inner.own_device_trust(address_id, device_id).await
    }
    pub async fn own_device_trust_list(&self) -> anyhow::Result<Vec<crate::db::own_devices::OwnDeviceTrustEntry>> {
        self.inner.own_device_trust_list().await
    }
    pub async fn import_group_history_page(&self, group: u64, since: u64, until: u64) -> anyhow::Result<HistoryImportPage> { self.inner.import_group_history_page(group,since,until).await }
    pub async fn handle_group_history_signal(&self, signal: crate::callbacks::GroupHistorySignal) -> anyhow::Result<()> {
        self.inner.handle_group_history_signal(signal).await
    }

    pub async fn replenish_key_packages(&self, count: usize) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name, self.inner.replenish_key_packages(count)).await
    }

    pub async fn create(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner: Arc::new(
                FireflyWsClient::create(
                    firefly_base_url,
                    firefly_base_ws_url,
                    retry_interval_in_ms,
                    callbacks,
                    key_stores_pathname,
                    request_timeout_in_ms,
                )
                .await?,
            ),
        })
    }

    pub async fn create_webtransport(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner: Arc::new(
                FireflyWsClient::create_webtransport(
                    firefly_base_url,
                    firefly_base_ws_url,
                    retry_interval_in_ms,
                    callbacks,
                    key_stores_pathname,
                    request_timeout_in_ms,
                )
                .await?,
            ),
        })
    }

    pub async fn create_with_transport(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
        transport: TransportProtocol,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner: Arc::new(
                FireflyWsClient::create_with_transport(
                    firefly_base_url,
                    firefly_base_ws_url,
                    retry_interval_in_ms,
                    callbacks,
                    key_stores_pathname,
                    request_timeout_in_ms,
                    transport,
                )
                .await?,
            ),
        })
    }

    pub async fn initialize_with_retrying(&self) -> anyhow::Result<()> {
        self.inner.initialize_with_retrying().await?;
        for group in self.inner.group_info_store.get_all().await? {
            for signal_type in [5,6,8] {
                self.inner.callbacks.on_group_history_signal(crate::callbacks::GroupHistorySignal{group_id:group.id,signal_type,request_id:0,chunk_id:0,username:self.inner.callbacks.name().to_string()}).await;
            }
        }
        Ok(())
    }
    pub async fn check_setup(&self) -> anyhow::Result<()> {
        self.inner.check_setup().await
    }

    pub async fn dispose(&self) {
        self.inner.dispose().await;
    }

    pub async fn read_user_messages_upto(
        &self,
        other: String,
        upto_message_id: u64,
    ) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.read_user_messages_upto(other, upto_message_id).await
            })
            .await
    }

    pub async fn encrypt_and_send(
        &self,
        to: String,
        payload: Vec<u8>,
    ) -> anyhow::Result<UserMessage> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.encrypt_and_send(to, payload).await
            })
            .await
    }

    pub async fn encrypt_and_send_with_type(
        &self,
        to: String,
        payload: Vec<u8>,
        message_type: u32,
    ) -> anyhow::Result<UserMessage> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.encrypt_and_send_with_type(to, payload, message_type).await
            })
            .await
    }

    pub async fn encrypt_and_send_pinned(
        &self,
        to: String,
        payload: Vec<u8>,
    ) -> anyhow::Result<UserMessage> {
        self.encrypt_and_send_with_type(to, payload, firefly_protos::MESSAGE_TYPE_PINNED).await
    }

    pub async fn encrypt_and_send_group(
        &self,
        groupId: u64,
        payload: Vec<u8>,
    ) -> anyhow::Result<u64> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                let message = deserialize_proto::<firefly::GroupMessageInner<'_>>(&payload)?;
                self.inner.upload_group_message(groupId, message, 0).await
            })
            .await
    }

    pub async fn encrypt_and_send_group_with_type(
        &self,
        groupId: u64,
        payload: Vec<u8>,
        message_type: u32,
    ) -> anyhow::Result<u64> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                let mut message = deserialize_proto::<firefly::GroupMessageInner<'_>>(&payload)?;
                message.message_type |= message_type;
                if let firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(ref mut p) = message.message {
                    p.message_type |= message_type;
                }
                self.inner.upload_group_message(groupId, message, 0).await
            })
            .await
    }

    pub async fn encrypt_and_send_group_pinned(
        &self,
        groupId: u64,
        payload: Vec<u8>,
    ) -> anyhow::Result<u64> {
        self.encrypt_and_send_group_with_type(groupId, payload, firefly_protos::MESSAGE_TYPE_PINNED).await
    }

    pub async fn set_group_message_pin(&self, group_id: u64, message_id: u64, pinned: bool) -> anyhow::Result<()> {
        let name=self.inner.callbacks.name().to_string();
        CURRENT_CLIENT.scope(name,self.inner.set_group_message_pin(group_id,message_id,pinned)).await
    }

    pub async fn re_encrypt_and_send_pinned_messages(&self, group_id: u64) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.re_encrypt_and_send_pinned_messages(group_id).await
            })
            .await
    }

    pub async fn upload_fcm_token(&self, token: Option<String>) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async { self.inner.upload_fcm_token(token).await })
            .await
    }

    pub fn get_connection_state(&self) -> ConnectionState {
        let guard = self.inner.state.read().unwrap();
        guard.clone()
    }

    /// `Some("webtransport" | "websocket")` while connected.
    pub fn current_transport(&self) -> Option<String> {
        self.inner.current_transport().map(|t| t.as_str().to_string())
    }

    pub async fn is_user_accepted(&self, username: String) -> bool {
        self.inner.is_user_accepted(&username).await
    }

    pub async fn accepted_users(&self) -> anyhow::Result<Vec<String>> {
        self.inner.accepted_users().await
    }

    pub async fn mark_request_notified(&self, username: String) -> anyhow::Result<bool> {
        self.inner.mark_request_notified(&username).await
    }

    pub async fn set_user_accepted(&self, other: String, accepted: bool) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, self.inner.set_user_accepted(&other, accepted))
            .await
    }

    pub async fn refresh_accepted_users(&self) -> anyhow::Result<Vec<String>> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, self.inner.refresh_accepted_users())
            .await
    }

    /// Backfills accepts from history kept outside this client (one time).
    pub async fn backfill_accepted_users(&self, candidates: Vec<String>) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(
                name,
                self.inner
                    .backfill_accepted_users(candidates, "message_requests_backfill_external_v1"),
            )
            .await
    }

    pub async fn get_requests_disabled(&self) -> anyhow::Result<bool> {
        self.inner.get_requests_disabled().await
    }

    pub async fn set_requests_disabled(&self, disabled: bool) -> anyhow::Result<()> {
        self.inner.set_requests_disabled(disabled).await
    }

    pub async fn get_presence(&self, usernames: Vec<String>) -> anyhow::Result<Vec<UserPresence>> {
        self.inner.get_presence(usernames).await
    }

    pub async fn get_presence_hidden(&self) -> anyhow::Result<bool> {
        self.inner.get_presence_hidden().await
    }

    pub async fn set_presence_hidden(&self, hidden: bool) -> anyhow::Result<()> {
        self.inner.set_presence_hidden(hidden).await
    }

    pub async fn get_group_members_presence(&self, group_id: u64) -> anyhow::Result<Vec<UserPresence>> {
        self.inner.get_group_members_presence(group_id).await
    }

    pub async fn create_with_endpoints(
        firefly_base_url: String,
        firefly_base_ws_url: String,
        firefly_base_wt_url: Option<String>,
        retry_interval_in_ms: u64,
        callbacks: Box<dyn FireflyWsClientCallback>,
        key_stores_pathname: String,
        request_timeout_in_ms: u64,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner: Arc::new(
                FireflyWsClient::create_with_endpoints(
                    firefly_base_url,
                    firefly_base_ws_url,
                    firefly_base_wt_url,
                    retry_interval_in_ms,
                    callbacks,
                    key_stores_pathname,
                    request_timeout_in_ms,
                )
                .await?,
            ),
        })
    }

    pub fn is_initialized(&self) -> bool {
        self.inner.is_initialized()
    }

    pub async fn get_conversations(&self, token: String) -> anyhow::Result<Vec<FfiConversation>> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async { self.inner.get_conversations(&token).await })
            .await
    }

    pub async fn create_group(
        &self,
        name: String,
        description: String,
        settings: u32,
    ) -> anyhow::Result<crate::db::group_stores::GroupInfo> {
        let id = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(id, async {
                self.inner.create_group(name, description, settings).await
            })
            .await
    }

    pub async fn create_private_channel(
        &self,
        parent_group_id: u64,
        name: String,
        channel_kind: u32,
        members: Vec<String>,
    ) -> anyhow::Result<FfiPrivateChannel> {
        let id = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(id, self.inner.create_private_channel(parent_group_id, name, channel_kind, members))
            .await
    }

    pub async fn delete_private_channel(&self, parent_group_id: u64, channel_id: u32) -> anyhow::Result<()> {
        let id = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(id, self.inner.delete_private_channel(parent_group_id, channel_id))
            .await
    }

    pub async fn history_enabled(&self, group_id: u64) -> anyhow::Result<bool> { self.inner.history_enabled(group_id).await }

    pub fn group_message_store(&self) -> GroupMessagesStore {
        self.inner.group_message_store()
    }

    pub fn messages_store(&self) -> MessagesStore {
        self.inner.messages_store()
    }

    pub async fn search_messages(
        &self,
        query: String,
        scope: SearchScope,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<SearchResultItem>> {
        self.inner.search_messages(&query, scope, limit, offset).await
    }

    pub async fn search_user_messages(
        &self,
        query: String,
        other: Option<String>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<SearchResultItem>> {
        self.inner
            .search_user_messages(&query, other.as_deref(), limit, offset)
            .await
    }

    pub async fn search_group_messages(
        &self,
        query: String,
        group_id: Option<u64>,
        channel_id: Option<u32>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<SearchResultItem>> {
        self.inner
            .search_group_messages(&query, group_id, channel_id, limit, offset)
            .await
    }

    pub fn favourite_messages_store(&self) -> FavouriteMessagesStore {
        self.inner.favourite_messages_store()
    }

    pub fn favorite_messages_store(&self) -> FavouriteMessagesStore {
        self.inner.favorite_messages_store()
    }

    pub async fn add_favourite(&self, favourite: FavouriteMessage) -> anyhow::Result<u64> {
        self.inner.add_favourite(favourite).await
    }

    pub async fn remove_user_favourite(
        &self,
        other: String,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.inner.remove_user_favourite(&other, message_id).await
    }

    pub async fn remove_group_favourite(
        &self,
        group_id: u64,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.inner.remove_group_favourite(group_id, message_id).await
    }

    pub async fn remove_favourite_by_id(&self, favourite_id: u64) -> anyhow::Result<bool> {
        self.inner.remove_favourite_by_id(favourite_id).await
    }

    pub async fn is_user_favourite(
        &self,
        other: String,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.inner.is_user_favourite(&other, message_id).await
    }

    pub async fn is_group_favourite(
        &self,
        group_id: u64,
        message_id: u64,
    ) -> anyhow::Result<bool> {
        self.inner.is_group_favourite(group_id, message_id).await
    }

    pub async fn get_favourites(
        &self,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.inner.get_favourites(limit, offset).await
    }

    pub async fn get_user_favourites(
        &self,
        other: Option<String>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.inner
            .get_user_favourites(other.as_deref(), limit, offset)
            .await
    }

    pub async fn get_group_favourites(
        &self,
        group_id: Option<u64>,
        channel_id: Option<u32>,
        limit: u32,
        offset: u32,
    ) -> anyhow::Result<Vec<FavouriteMessage>> {
        self.inner
            .get_group_favourites(group_id, channel_id, limit, offset)
            .await
    }

    pub fn group_info_store(&self) -> GroupInfoStore {
        self.inner.group_info_store.clone()
    }

    pub async fn get_group_extension(&self, groupId: u64) -> anyhow::Result<Vec<u8>> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.get_group_extension(groupId).await
            })
            .await
    }

    pub async fn export_group_meeting_key(&self, groupId: u64) -> anyhow::Result<Vec<u8>> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.export_group_meeting_key(groupId).await
            })
            .await
    }

    pub async fn process_group_message(
        &self,
        groupId: u64,
        message: Vec<u8>,
    ) -> anyhow::Result<crate::group::FireflyMlsReceivedMessage> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                let client = self.inner.ensure_mls_client_initialized().await?;
                let group_info = self.inner.group_info_store.get(groupId).await?;

                let group = client.load_group(groupId, group_info.identifier).await?;

                group.process(message).await
            })
            .await
    }

    pub async fn load_all_groups(&self) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                let client = self.inner.ensure_mls_client_initialized().await?;
                client.load_all_groups().await?;
                Ok(())
            })
            .await
    }

    pub async fn update_group_users(
        &self,
        groupId: u64,
        users: Vec<crate::group::UpdateUserProposalFfi>,
    ) -> anyhow::Result<u64> {
        self.inner.update_group_users(groupId, users).await
    }

    pub async fn update_group_channel(
        &self,
        groupId: u64,
        id: u32,
        delete: bool,
        name: String,
        channel_ty: u8,
        default_permissions: u32,
    ) -> anyhow::Result<u64> {
        self.inner
            .update_group_channel(groupId, id, delete, name, channel_ty, default_permissions)
            .await
    }

    pub async fn update_group_roles(
        &self,
        groupId: u64,
        roles: Vec<crate::group::UpdateRoleProposalFfi>,
    ) -> anyhow::Result<u64> {
        self.inner.update_group_roles(groupId, roles).await
    }

    pub async fn update_group_roles_in_channel(
        &self,
        groupId: u64,
        channel_id: u32,
        roles: Vec<crate::group::UpdateRoleProposalFfi>,
    ) -> anyhow::Result<u64> {
        self.inner
            .update_group_roles_in_channel(groupId, channel_id, roles)
            .await
    }

    pub async fn add_group_member(
        &self,
        groupId: u64,
        username: String,
        role_id: u32,
    ) -> anyhow::Result<()> {
        self.inner
            .add_group_member(groupId, username, role_id)
            .await
    }

    pub async fn request_re_add(&self, group_ids: Vec<u64>) -> anyhow::Result<()> {
        self.inner.request_re_add(group_ids).await
    }

    pub async fn kick_group_member(&self, groupId: u64, username: String) -> anyhow::Result<()> {
        self.inner.kick_group_member(groupId, username).await
    }

    pub async fn leave_group(&self, groupId: u64) -> anyhow::Result<()> {
        self.inner.leave_group(groupId).await
    }

    pub async fn report_message(
        &self,
        request: &crate::message_reports::MessageReportRequest,
        direct_messages: &MessagesStore,
    ) -> anyhow::Result<crate::message_reports::MessageReportOutcome> {
        self.inner.report_message(request, direct_messages).await
    }

    pub async fn delete_group(&self, groupId: u64) -> anyhow::Result<()> {
        self.inner.delete_group(groupId).await
    }

    pub async fn create_join_link(
        &self,
        group_id: u64,
        expires_in_seconds: u64,
        max_uses: u32,
    ) -> anyhow::Result<String> {
        self.inner
            .create_join_link(group_id, expires_in_seconds, max_uses)
            .await
    }

    pub async fn join_via_link(&self, token: &str) -> anyhow::Result<()> {
        self.inner.join_via_link(token).await
    }

    pub fn generate_call_id(&self) -> u64 {
        self.inner.generate_call_id()
    }

    pub async fn initiate_call(
        &self,
        call_id: u64,
        receiver_username: String,
        sdp_offer: String,
    ) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner
                    .initiate_call(call_id, receiver_username, sdp_offer)
                    .await
            })
            .await
    }

    pub async fn accept_call(
        &self,
        call_id: u64,
        caller_username: String,
        sdp_answer: String,
    ) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner
                    .accept_call(call_id, caller_username, sdp_answer)
                    .await
            })
            .await
    }

    pub async fn reject_call(&self, call_id: u64, caller_username: String) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.reject_call(call_id, caller_username).await
            })
            .await
    }

    pub async fn cancel_call(&self, call_id: u64, receiver_username: String) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.cancel_call(call_id, receiver_username).await
            })
            .await
    }

    pub async fn hangup_call(&self, call_id: u64, other_username: String) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.hangup_call(call_id, other_username).await
            })
            .await
    }

    pub async fn send_ice_candidate(
        &self,
        call_id: u64,
        other_username: String,
        candidate: String,
        sdp_mid: String,
        sdp_m_line_index: i32,
    ) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner
                    .send_ice_candidate(
                        call_id,
                        other_username,
                        candidate,
                        sdp_mid,
                        sdp_m_line_index,
                    )
                    .await
            })
            .await
    }

    /// Groups the user can open. Read from the server and cached, so the list still renders
    /// from local data when the server can't be reached.
    pub async fn get_group_infos(&self) -> anyhow::Result<Vec<FfiGroupInfo>> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                match self.fetch_group_infos().await {
                    Ok(groups) => {
                        if let Err(e) = self.inner.cache_group_infos(&groups).await {
                            log::warn!("failed to cache group infos: {e:#}");
                        }
                        Ok(groups)
                    }
                    Err(e) => {
                        log::warn!("listing groups from the server failed, using local data: {e:#}");
                        self.inner.local_group_infos().await
                    }
                }
            })
            .await
    }

    /// The group list from local data only (last server list plus joined groups), for an
    /// instant first render before `get_group_infos` reaches the server.
    pub async fn get_local_group_infos(&self) -> anyhow::Result<Vec<FfiGroupInfo>> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async { self.inner.local_group_infos().await })
            .await
    }

    async fn fetch_group_infos(&self) -> anyhow::Result<Vec<FfiGroupInfo>> {
        // 1. Fetch server groups
        let token = self.inner
            .callbacks
            .get_access_token()
            .await
            .context("token not found")?;

        // privateChannels=1: this client shows private channels inside their group.
        let url = format!("{}/groups?privateChannels=1", self.inner.firefly_base_url);
        let response = HTTP_CLIENT.get(url).bearer_auth(&token).send().await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "unexpected status [{}] {}",
                response.status(),
                response.text().await?
            ));
        }

        let bytes = response.bytes().await?;
        let groups = deserialize_proto::<firefly::Groups<'_>>(&bytes)?;

        // 2. Fetch local group infos to check which ones we have keys for
        let local_groups = self.inner.group_info_store.get_all().await.unwrap_or_default();
        let local_ids: std::collections::HashSet<u64> = local_groups.iter().map(|g| g.id).collect();

        let claims = get_claims_from_token(&token).context("failed to parse claims")?;
        let username = claims.uname.to_string();

        if let Err(err) = crate::private_channels::record_links(
            &self.inner.key_value_store,
            groups.groups.iter().filter(|g| g.parent_group_id != 0).map(|g| {
                (g.id, crate::private_channels::PrivateChannelLink { parent_group_id: g.parent_group_id, channel_id: g.parent_channel_id })
            }),
        )
        .await
        {
            log::warn!("failed to record private channel links: {err:#}");
        }

        let mut result = Vec::new();
        for group in groups.groups {
            let has_local_keys = local_ids.contains(&group.id);
            let is_pending = group.pending;
            let is_owner = group.owner == username;

            // We include the group if:
            // - it is in local_groups (meaning we are a member and have keys)
            // - OR it is pending (waiting for approval)
            // - OR the current user is the owner (so they can see and delete it)
            if has_local_keys {
                // Renames reach other devices through the server (see `groupUpdated`); this
                // catches the ones a device missed while offline.
                if let Some(local) = local_groups.iter().find(|g| g.id == group.id) {
                    if local.name != group.name || local.description != group.description {
                        let _ = self
                            .inner
                            .group_info_store
                            .set(group.id, group.name.to_string(), group.description.to_string(), local.identifier.clone())
                            .await;
                    }
                }
            }
            if has_local_keys || is_pending || is_owner {
                result.push(FfiGroupInfo {
                    id: group.id,
                    name: group.name.into_owned(),
                    description: group.description.into_owned(),
                    pending: is_pending,
                    owner: group.owner.into_owned(),
                    has_local_state: has_local_keys,
                    parent_group_id: group.parent_group_id,
                    parent_channel_id: group.parent_channel_id,
                });
            }
        }

        let missing: Vec<u64> = result.iter().filter(|g| !g.has_local_state && !g.pending).map(|g| g.id).collect();
        if !missing.is_empty() {
            self.inner.request_missing_group_re_adds(missing).await;
        }

        Ok(result)
    }

    pub async fn get_online_status(&self, usernames: Vec<String>) -> anyhow::Result<Vec<String>> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.get_online_status(usernames).await
            })
            .await
    }

    pub async fn sync_group_joins_and_readds(&self) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner.sync_group_joins_and_readds().await
            })
            .await
    }

    pub fn address_id(&self) -> u64 {
        self.inner.address_id()
    }

    /// See [`FireflyWsClient::set_device_name`].
    pub fn set_device_name(&self, name: &str) {
        self.inner.set_device_name(name);
    }

    /// See [`FireflyWsClient::device_limit`].
    pub fn device_limit(&self) -> Option<Vec<RegisteredDevice>> {
        self.inner.device_limit()
    }

    /// The address this device registered with the server earlier, read from local storage;
    /// 0 means connecting will register a brand new device (which may evict another one).
    pub async fn registered_address_id(&self) -> anyhow::Result<u64> {
        let identity = self.inner.key_stores.store().identity_store.get_full_identity_key_pair().await?;
        Ok(identity.id as u64)
    }

    pub async fn get_device_id(&self) -> u32 {
        self.inner.get_device_id().await
    }

    pub async fn ping_device(
        &self,
        call_id: u64,
        target_username: String,
    ) -> anyhow::Result<()> {
        let name = self.inner.callbacks.name().to_string();
        CURRENT_CLIENT
            .scope(name, async {
                self.inner
                    .send_call_signal(
                        call_id,
                        target_username,
                        firefly_protos::firefly::CallSignalType::CALL_DISMISS,
                        "ping".to_string(),
                        "".to_string(),
                        0,
                        "".to_string(),
                    )
                    .await
            })
            .await
    }
}

pub type FireflyWtClient = FireflyWsClient;
pub type FfiFireflyWtClient = FfiFireflyWsClient;


#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn url_normalisation() {
        assert_eq!(to_wt_url("wss://firefly.lupyd.com/"), "https://firefly.lupyd.com");
        assert_eq!(to_wt_url("ws://127.0.0.1:39205"), "https://127.0.0.1:39205");
        assert_eq!(to_wt_url("https://firefly.lupyd.com:39205/"), "https://firefly.lupyd.com:39205");
        assert_eq!(to_ws_url("https://firefly.lupyd.com/"), "wss://firefly.lupyd.com");
        assert_eq!(to_ws_url("http://127.0.0.1:39205"), "ws://127.0.0.1:39205");
        assert_eq!(to_ws_url("wss://firefly.lupyd.com/"), "wss://firefly.lupyd.com");
    }

    #[test]
    fn wt_backoff_grows_and_caps() {
        let mut b = WtBackoff::default();
        assert!(b.allowed(0));
        b.record_failure(0);
        assert!(!b.allowed(59_999));
        assert!(b.allowed(60_000));
        for _ in 0..20 {
            b.record_failure(0);
        }
        assert_eq!(b.retry_after_ms, WT_BACKOFF_MAX.as_millis() as u64);
        b.record_success();
        assert!(b.allowed(0));
    }

    #[test]
    fn reconnect_delay_is_bounded() {
        let base = Duration::from_secs(1);
        assert_eq!(reconnect_delay(base, 0), base);
        assert_eq!(reconnect_delay(base, 1), base);
        for failures in 2..50 {
            let d = reconnect_delay(base, failures);
            assert!(d >= base.mul_f64(0.8), "{d:?}");
            assert!(d <= Duration::from_secs(36), "{d:?}");
        }
    }
}

#[cfg(all(test, not(feature = "test-hooks")))]
mod test_hook_tests {
    #[test]
    fn test_overrides_are_ignored_without_the_feature() {
        // SAFETY: no other test in this binary reads these variables.
        unsafe {
            std::env::set_var("FIREFLY_WT_INSECURE", "1");
            std::env::set_var("FIREFLY_WT_CERT_SHA256", "00".repeat(32));
            std::env::set_var("WT_HOST", "attacker.example");
        }
        for name in ["FIREFLY_WT_INSECURE", "FIREFLY_WT_CERT_SHA256", "WT_HOST"] {
            assert_eq!(super::test_hook_env(name), None, "{name} must not be read in release builds");
        }
    }
}

#[cfg(test)]
mod group_message_salt_tests {
    use super::*;

    /// The salt upload_group_message appends is skipped by readers, and two sends of the same
    /// message hash differently.
    #[test]
    fn salted_group_message_decodes_and_hashes_apart() {
        let inner = firefly::GroupMessageInner {
            channelId: 7,
            message_type: 0,
            message: firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(firefly::MessagePayload {
                text: "ok".into(),
                ..Default::default()
            }),
        };
        let salted = |salt: u64| {
            let mut bytes = serialize_proto(&inner).unwrap().to_vec();
            bytes.push(GROUP_MESSAGE_SALT_TAG);
            bytes.extend_from_slice(&salt.to_le_bytes());
            bytes
        };
        let (a, b) = (salted(1), salted(2));
        let decoded = deserialize_proto::<firefly::GroupMessageInner>(&a).unwrap();
        assert_eq!(decoded.channelId, 7);
        match decoded.message {
            firefly::mod_GroupMessageInner::OneOfmessage::messagePayload(p) => assert_eq!(p.text, "ok"),
            _ => panic!("payload lost"),
        }
        assert_ne!(firefly_protos::message_hash(&a), firefly_protos::message_hash(&b));
    }
}
